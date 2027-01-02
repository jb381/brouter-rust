//! Criterion benchmarks for BRouter Rust routing, `.rd5` verification, profile caching,
//! HTTP metadata endpoints, and parameter parsing.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use brouter_codec::MicroCacheBuilder;
use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata, NodeEvaluator};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::{
    FileSegmentSource, MemorySegmentSource, SegmentSource, rd5_diff::write_rd5_container,
};
use brouter_server::ProfileStore;
use brouter_server::download::verify_rd5_file_strict;
use brouter_server::http::{AppState, build_router};
use brouter_server::params::{parse_form_urlencoded, parse_nogo_shapes, parse_nogos};
use brouter_util::RawCoord;
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use tokio::sync::Semaphore;
use tower::ServiceExt;

/// RAII temp directory guard so panics or early returns never leak files under `/tmp`.
struct TempDir {
    path: PathBuf,
}

impl std::fmt::Debug for TempDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TempDir").field("path", &self.path).finish()
    }
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{nonce}", std::process::id()));
        fs::create_dir_all(&path).expect("create benchmark temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn encode_node_sample(lookups: &LookupMetadata, tags: &[(&str, &str)]) -> Vec<u8> {
    let mut ld = lookups.node.new_lookup_data();
    for &(k, v) in tags {
        lookups.node.add_tag_to_data(k, v, &mut ld);
    }
    lookups.node.encode(&ld).unwrap_or_default()
}

fn bench_node_eval_and_crossing(c: &mut Criterion) {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let empty = HashMap::new();
    let trekking = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/trekking.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("trekking"),
    );
    let car_vario = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/car-vario.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("car-vario"),
    );

    let samples: Vec<Vec<u8>> = vec![
        encode_node_sample(&lookups, &[("highway", "traffic_signals")]),
        encode_node_sample(
            &lookups,
            &[("highway", "crossing"), ("estimated_crossing_class", "4")],
        ),
        encode_node_sample(&lookups, &[("barrier", "gate")]),
        encode_node_sample(&lookups, &[("barrier", "bollard")]),
        encode_node_sample(&lookups, &[("highway", "stop")]),
        encode_node_sample(&lookups, &[("railway", "level_crossing")]),
        encode_node_sample(&lookups, &[("barrier", "toll_booth")]),
        encode_node_sample(&lookups, &[("highway", "bus_stop")]),
    ];

    let mut way_outputs = vec![0.0f32; car_vario.way.output_var_indices.len()];
    way_outputs[car_vario.node.foreign_var_indices[0]] = 25.0;

    let mut group = c.benchmark_group("node_eval");
    group.throughput(Throughput::Elements(samples.len() as u64));

    // 1. Trekking node evaluation (pure context: !uses_foreign_vars)
    {
        let mut eval = NodeEvaluator::new(Arc::clone(&trekking));
        group.bench_function("trekking_uncached_batch8", |b| {
            b.iter(|| {
                let mut acc = 0.0f32;
                for (i, ab) in samples.iter().enumerate() {
                    let nb = eval.evaluate_uncached(i & 1 == 1, ab, None);
                    acc += nb.initial_cost;
                }
                std::hint::black_box(acc)
            });
        });

        let mut eval_bytes = NodeEvaluator::new(Arc::clone(&trekking));
        for (i, ab) in samples.iter().enumerate() {
            eval_bytes.evaluate(i & 1 == 1, ab, None);
        }
        group.bench_function("trekking_cached_bytes_batch8", |b| {
            b.iter(|| {
                let mut acc = 0.0f32;
                for (i, ab) in samples.iter().enumerate() {
                    let nb = eval_bytes.evaluate(i & 1 == 1, ab, None);
                    acc += nb.initial_cost;
                }
                std::hint::black_box(acc)
            });
        });

        let mut eval_id = NodeEvaluator::new(Arc::clone(&trekking));
        for (i, ab) in samples.iter().enumerate() {
            eval_id.evaluate_by_id(i & 1 == 1, 1, Some(i as u32), ab, None);
        }
        group.bench_function("trekking_cached_by_id_batch8", |b| {
            b.iter(|| {
                let mut acc = 0.0f32;
                for (i, ab) in samples.iter().enumerate() {
                    let nb = eval_id.evaluate_by_id(i & 1 == 1, 1, Some(i as u32), ab, None);
                    acc += nb.initial_cost;
                }
                std::hint::black_box(acc)
            });
        });
    }

    // 2. Car-vario node evaluation (foreign var context: way:priorityclassifier)
    {
        let mut eval = NodeEvaluator::new(Arc::clone(&car_vario));
        group.bench_function("car_vario_uncached_batch8", |b| {
            b.iter(|| {
                let mut acc = 0.0f32;
                for ab in &samples {
                    let nb = eval.evaluate_uncached(false, ab, Some(&way_outputs));
                    acc += nb.initial_cost + nb.max_speed;
                }
                std::hint::black_box(acc)
            });
        });

        let mut eval_id = NodeEvaluator::new(Arc::clone(&car_vario));
        for (i, ab) in samples.iter().enumerate() {
            eval_id.evaluate_by_id(false, 1, Some(i as u32), ab, Some(&way_outputs));
        }
        group.bench_function("car_vario_cached_by_id_batch8", |b| {
            b.iter(|| {
                let mut acc = 0.0f32;
                for (i, ab) in samples.iter().enumerate() {
                    let nb =
                        eval_id.evaluate_by_id(false, 1, Some(i as u32), ab, Some(&way_outputs));
                    acc += nb.initial_cost + nb.max_speed;
                }
                std::hint::black_box(acc)
            });
        });
    }
    group.finish();

    // 3. Bike crossing class lookup: legacy string alloc vs zero-alloc varbits scan
    {
        let crossing_lookup = lookups
            .node
            .resolve_crossing_class_lookup()
            .expect("crossing lookup");
        let mut group = c.benchmark_group("crossing_lookup");
        group.throughput(Throughput::Elements(samples.len() as u64));
        group.bench_function("legacy_string_batch8", |b| {
            b.iter(|| {
                let mut sum = 0usize;
                for ab in &samples {
                    let node_tags = lookups.node.key_value_description(false, ab);
                    if let Some(pos) = node_tags.find("estimated_crossing_class=")
                        && let Some(ch) = node_tags[pos + 25..].chars().next()
                        && let Some(ci) = ch.to_digit(10).and_then(|d| d.checked_sub(1))
                        && ci < 6
                    {
                        sum += ci as usize;
                    }
                }
                std::hint::black_box(sum)
            });
        });
        group.bench_function("zero_alloc_batch8", |b| {
            b.iter(|| {
                let mut sum = 0usize;
                for ab in &samples {
                    if let Some(ci) = crossing_lookup.class_index(&lookups.node, ab) {
                        sum += ci;
                    }
                }
                std::hint::black_box(sum)
            });
        });
        group.finish();
    }
}

fn urban_grid(lookups: &LookupMetadata) -> (MemorySegmentSource, RoutingRequest) {
    const SIZE: i32 = 20;
    const STEP: i32 = 1_000;
    const DIVISOR: i32 = 32;
    let lon_cell = 188 * DIVISOR + 24;
    let lat_cell = 140 * DIVISOR;
    let cell_size = 1_000_000 / DIVISOR;
    let coord = |x, y| {
        RawCoord::new(
            lon_cell * cell_size + x + STEP,
            lat_cell * cell_size + y + STEP,
        )
    };

    let way_tags = |highway| {
        let mut data = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", highway, &mut data);
        lookups.way.encode(&data).expect("street tags")
    };
    let primary = way_tags("primary");
    let residential = way_tags("residential");
    let crossing = encode_node_sample(
        lookups,
        &[("highway", "crossing"), ("estimated_crossing_class", "4")],
    );

    let mut builder = MicroCacheBuilder::new(lon_cell, lat_cell, DIVISOR);
    let mut nodes: Vec<_> = (0..SIZE)
        .flat_map(|x| (0..SIZE).map(move |y| (x, y, coord(x * STEP, y * STEP))))
        .collect();
    nodes.sort_by_key(|&(_, _, point)| builder.shrink_id(point.pack_id()));
    for (x, y, point) in nodes {
        let writer = builder.writer_mut();
        writer.write_bool(false);
        writer.write_i16(400);
        writer.write_var_bytes(Some(&crossing));
        for (dx, dy, tags) in [
            (1, 0, &primary),
            (-1, 0, &primary),
            (0, 1, &residential),
            (0, -1, &residential),
        ] {
            if (0..SIZE).contains(&(x + dx)) && (0..SIZE).contains(&(y + dy)) {
                let size = writer.write_size_placeholder();
                writer.write_var_i32(dx * STEP);
                writer.write_var_i32(dy * STEP);
                writer.write_mode_and_desc(dx < 0 || dy < 0, Some(tags));
                writer.inject_size(size);
            }
        }
        builder.finish_node(point.pack_id());
    }

    let mut subcells = vec![None; 1024];
    subcells[24] = Some(builder.finish().encode().expect("urban grid microcache"));
    let mut tiles = std::array::from_fn(|_| None);
    tiles[15] = Some(subcells); // E8_N50 within E5_N50
    let mut source = MemorySegmentSource::new();
    source.insert(
        "E5_N50.rd5",
        write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles),
    );

    // Start on a primary street and finish on a residential street to force a crossing.
    let mut request = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coord(STEP / 2, 0)),
        WaypointInput::from_coord("to", coord((SIZE - 1) * STEP, (SIZE - 2) * STEP + STEP / 2)),
    ]);
    request.format = OutputFormat::GeoJson;
    request.skip_format = true;
    (source, request)
}

fn bench_routing(c: &mut Criterion) {
    let tmp = TempDir::new("brouter_bench");
    let seg_dir = tmp.path().join("segments");

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();

    build_segments(&MapCreatorConfig {
        pbf_path: root.join("fixtures/map-creator/dreieich.pbf"),
        lookups_path: root.join("fixtures/profiles2/lookups.dat"),
        filter_profile_path: root.join("fixtures/profiles2/all.brf"),
        report_profile_path: Some(root.join("fixtures/profiles2/trekking.brf")),
        check_profile_path: Some(root.join("fixtures/profiles2/softaccess.brf")),
        elevation_dir: Some(root.join("fixtures/map-creator")),
        elevation_fallback_dir: None,
        output_dir: seg_dir.clone(),
        skip_encoding_check: true,
    })
    .expect("build_segments for benchmark");

    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let empty = HashMap::new();
    let trekking = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/trekking.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("trekking profile"),
    );
    let car_vario = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/car-vario.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("car-vario profile"),
    );

    let cached_source = Arc::new(FileSegmentSource::new(&seg_dir)) as Arc<dyn SegmentSource>;
    let uncached_source = Arc::new(FileSegmentSource::new(&seg_dir).with_tile_cache_bytes(0))
        as Arc<dyn SegmentSource>;

    // Hoist engine construction outside timed closures.
    let engine_cached_trekking =
        RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&trekking));
    let engine_uncached_trekking =
        RoutingEngine::new(Arc::clone(&uncached_source), Arc::clone(&trekking));
    let engine_cached_car_vario =
        RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&car_vario));

    // Pure routing request: skip GPX/GeoJSON serialization for routing-only benchmarks.
    let mut req = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
        WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
    ]);
    req.format = OutputFormat::GeoJson;
    req.skip_format = true;

    let mut group = c.benchmark_group("routing");
    group.throughput(Throughput::Elements(1));

    group.bench_function("dreieich_trekking_cached_tiles_unformatted", |b| {
        b.iter(|| {
            let out = engine_cached_trekking.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    group.bench_function("dreieich_trekking_uncached_tiles_unformatted", |b| {
        b.iter(|| {
            let out = engine_uncached_trekking.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    group.bench_function("dreieich_car_vario_cached_unformatted", |b| {
        b.iter(|| {
            let out = engine_cached_car_vario.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    // Dedicated formatting benchmarks (skip_format = false).
    let mut alt_gpx_req = req.clone();
    alt_gpx_req.alternative_idx = 1;
    alt_gpx_req.format = OutputFormat::Gpx;
    alt_gpx_req.skip_format = false;
    let gpx_len = engine_cached_trekking
        .route(&alt_gpx_req)
        .expect("alt gpx route")
        .formatted
        .len();
    group.throughput(Throughput::Bytes(gpx_len as u64));
    group.bench_function("dreieich_trekking_alt1_formatted_gpx", |b| {
        b.iter(|| {
            let out = engine_cached_trekking
                .route(&alt_gpx_req)
                .expect("alt route ok");
            std::hint::black_box(out.formatted.len())
        });
    });

    let mut formatted_geojson_req = req.clone();
    formatted_geojson_req.skip_format = false;
    formatted_geojson_req.format = OutputFormat::GeoJson;
    let geojson_len = engine_cached_trekking
        .route(&formatted_geojson_req)
        .expect("formatted geojson route")
        .formatted
        .len();
    group.throughput(Throughput::Bytes(geojson_len as u64));
    group.bench_function("dreieich_trekking_formatted_geojson", |b| {
        b.iter(|| {
            let out = engine_cached_trekking
                .route(&formatted_geojson_req)
                .expect("route ok");
            std::hint::black_box(out.formatted.len())
        });
    });

    let expected_distance = engine_cached_trekking
        .route(&req)
        .expect("baseline route ok")
        .track
        .unwrap()
        .distance;
    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(4);
        for _ in 0..4 {
            let engine = &engine_cached_trekking;
            let r = &req;
            handles.push(s.spawn(move || {
                engine
                    .route(r)
                    .expect("concurrent route ok")
                    .track
                    .unwrap()
                    .distance
            }));
        }
        let total: i32 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, expected_distance * 4);
    });
    struct AbortOnPanic;
    impl Drop for AbortOnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                std::process::abort();
            }
        }
    }
    group.throughput(Throughput::Elements(4));
    {
        let n_threads = 4usize;
        let ready = Barrier::new(n_threads + 1);
        let go = Barrier::new(n_threads + 1);
        let done = Barrier::new(n_threads + 1);
        let current_iters = AtomicU64::new(0);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let _panic_guard = AbortOnPanic;
            for _ in 0..n_threads {
                let engine = &engine_cached_trekking;
                let r = &req;
                let ready = &ready;
                let go = &go;
                let done = &done;
                let current_iters = &current_iters;
                let stop = &stop;
                s.spawn(move || {
                    let _panic_guard = AbortOnPanic;
                    loop {
                        ready.wait();
                        go.wait();
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let iters = current_iters.load(Ordering::Acquire);
                        let mut total = 0i32;
                        for _ in 0..iters {
                            total = total.wrapping_add(
                                engine
                                    .route(r)
                                    .expect("concurrent route ok")
                                    .track
                                    .unwrap()
                                    .distance,
                            );
                        }
                        std::hint::black_box(total);
                        done.wait();
                    }
                });
            }
            group.bench_function("dreieich_trekking_4way_concurrent_unformatted", |b| {
                b.iter_custom(|iters| {
                    if iters == 0 {
                        return Duration::ZERO;
                    }
                    ready.wait();
                    current_iters.store(iters, Ordering::Release);
                    let start = Instant::now();
                    go.wait();
                    done.wait();
                    start.elapsed()
                });
            });
            ready.wait();
            stop.store(true, Ordering::Release);
            go.wait();
        });
    }

    let (urban_source, urban_req) = urban_grid(&lookups);
    let urban_source: Arc<dyn SegmentSource> = Arc::new(urban_source);
    let crossing_source = fs::read_to_string(root.join("fixtures/profiles2/trekking.brf"))
        .expect("trekking source")
        .replacen(
            "---context:way",
            "assign consider_crossing = true\n\
             assign crossing_Prio_H = 20\n\
             assign crossing_Prio_L = 15\n\
             assign cost_ToLeft_from_H_class4 = 100\n\
             assign cost_ToRight_from_H_class4 = 100\n\
             ---context:way",
            1,
        );
    let trekking_crossing = Arc::new(
        CompiledProfile::compile(
            "trekking_crossing",
            &crossing_source,
            Arc::clone(&lookups),
            &empty,
            false,
        )
        .expect("trekking crossing profile"),
    );
    let engine_urban_trekking = RoutingEngine::new(Arc::clone(&urban_source), Arc::clone(&trekking));
    let engine_urban_crossing =
        RoutingEngine::new(Arc::clone(&urban_source), Arc::clone(&trekking_crossing));
    let urban_base = engine_urban_trekking
        .route_track(&urban_req)
        .expect("urban baseline route");
    let urban_crossing = engine_urban_crossing
        .route_track(&urban_req)
        .expect("urban crossing route");
    assert!(urban_crossing.cost > urban_base.cost);
    group.throughput(Throughput::Elements(1));
    group.bench_function("urban_trekking_crossing_unformatted", |b| {
        b.iter(|| {
            std::hint::black_box(
                engine_urban_crossing
                    .route_track(&urban_req)
                    .expect("urban route")
                    .distance,
            )
        });
    });

    for alt_idx in 1u8..=3 {
        let mut alt_req = req.clone();
        alt_req.alternative_idx = alt_idx;

        group.bench_function(
            format!("dreieich_trekking_alt{alt_idx}_cached_tiles_unformatted"),
            |b| {
                b.iter(|| {
                    let out = engine_cached_trekking.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );

        group.bench_function(
            format!("dreieich_trekking_alt{alt_idx}_uncached_tiles_unformatted"),
            |b| {
                b.iter(|| {
                    let out = engine_uncached_trekking.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );

        group.bench_function(
            format!("dreieich_car_vario_alt{alt_idx}_cached_unformatted"),
            |b| {
                b.iter(|| {
                    let out = engine_cached_car_vario.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );
    }

    group.finish();
}

fn bench_server_io_and_cache(c: &mut Criterion) {
    let tmp = TempDir::new("brouter_server_bench");
    let seg_dir = tmp.path().join("segments");
    fs::create_dir_all(&seg_dir).unwrap();

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    let profiles_dir = root.join("fixtures/profiles2");
    let lookups_path = profiles_dir.join("lookups.dat");

    // 1. Realistic multi-subfile .rd5 container (25 sub-files x 256 micro-tiles = 6,400 blocks, ~8 MiB)
    let block_payload = vec![0xA5u8; 1280];
    let tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|t| {
        let mut sub_tiles = vec![None; 1024];
        for (i, slot) in sub_tiles.iter_mut().enumerate().take(256) {
            let mut data = block_payload.clone();
            data[0] = (t as u8).wrapping_add(i as u8);
            *slot = Some(data);
        }
        Some(sub_tiles)
    });
    let synthetic_rd5 = write_rd5_container(10, 1_700_000_000, 3, &tiles);
    let rd5_path = seg_dir.join("E5_N50.rd5");
    fs::write(&rd5_path, &synthetic_rd5).unwrap();
    // Add a few extra .rd5 files so /api/segments scans multiple entries
    for name in ["E5_N45.rd5", "E10_N50.rd5", "E10_N45.rd5", "E0_N50.rd5"] {
        fs::write(seg_dir.join(name), &synthetic_rd5[..512]).unwrap();
    }

    {
        let mut group = c.benchmark_group("verify_rd5");
        group.throughput(Throughput::Bytes(synthetic_rd5.len() as u64));
        group.bench_function("verify_file_strict_6400_blocks", |b| {
            b.iter(|| {
                verify_rd5_file_strict(&rd5_path, "E5_N50").expect("strict verify ok");
            });
        });
        group.finish();
    }

    // 2. ProfileStore base hit, concurrent hit, unknown-override isolation, and cold singleflight
    let store = Arc::new(
        ProfileStore::new(&lookups_path, &profiles_dir, None, None).expect("profile store"),
    );
    let empty = HashMap::new();
    let trekking_base = store
        .get_compiled("trekking", &empty)
        .expect("warm trekking");

    {
        let mut group = c.benchmark_group("profile_store");
        group.throughput(Throughput::Elements(1));
        group.bench_function("base_hit_single", |b| {
            b.iter(|| {
                let p = store.get_compiled("trekking", &empty).expect("hit");
                std::hint::black_box(p.way.total_vars)
            });
        });

        group.throughput(Throughput::Elements(64));
        group.bench_function("base_hit_8t_concurrent_64_calls", |b| {
            b.iter(|| {
                std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(8);
                    for _ in 0..8 {
                        let st = Arc::clone(&store);
                        handles.push(s.spawn(move || {
                            let empty_local = HashMap::new();
                            let mut acc = 0usize;
                            for _ in 0..8 {
                                let p = st.get_compiled("trekking", &empty_local).expect("hit");
                                acc += p.way.total_vars;
                            }
                            acc
                        }));
                    }
                    let mut total = 0usize;
                    for h in handles {
                        total += h.join().unwrap();
                    }
                    std::hint::black_box(total)
                })
            });
        });

        // Prebuild one-entry override maps and verify unknown overrides reuse the cached base
        // profile outside the timed region so the hot loop has no allocations or asserts.
        let override_maps: Vec<HashMap<String, String>> = (0..1024)
            .map(|i| {
                let mut ov = HashMap::with_capacity(1);
                ov.insert(format!("unknown_cachebust_{i}"), "1".to_owned());
                ov
            })
            .collect();
        for ov in override_maps.iter().take(16) {
            let p = store.get_compiled("trekking", ov).expect("compiled");
            assert!(
                Arc::ptr_eq(&p, &trekking_base),
                "unknown overrides must reuse the cached base profile Arc"
            );
        }
        let mut unknown_index = 0usize;
        group.throughput(Throughput::Elements(1));
        group.bench_function("unknown_override_thrash", |b| {
            b.iter(|| {
                let ov = &override_maps[unknown_index % override_maps.len()];
                unknown_index = unknown_index.wrapping_add(1);
                let p = store.get_compiled("trekking", ov).expect("compiled");
                std::hint::black_box(p.way.total_vars)
            });
        });

        group.throughput(Throughput::Elements(8));
        group.bench_function("cold_compile_8t_stampede", |b| {
            b.iter_batched(
                || {
                    Arc::new(
                        ProfileStore::new(&lookups_path, &profiles_dir, None, None)
                            .expect("fresh store"),
                    )
                },
                |fresh_store| {
                    std::thread::scope(|s| {
                        let barrier = Arc::new(std::sync::Barrier::new(8));
                        let mut handles = Vec::with_capacity(8);
                        for _ in 0..8 {
                            let st = Arc::clone(&fresh_store);
                            let bar = Arc::clone(&barrier);
                            handles.push(s.spawn(move || {
                                let empty_local = HashMap::new();
                                bar.wait();
                                st.get_compiled("trekking", &empty_local)
                                    .expect("cold compile")
                                    .way
                                    .total_vars
                            }));
                        }
                        let mut total = 0usize;
                        for h in handles {
                            total += h.join().unwrap();
                        }
                        std::hint::black_box(total)
                    })
                },
                BatchSize::SmallInput,
            );
        });
        group.finish();
    }

    // 3. HTTP /api/profiles & /api/segments throughput
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = build_router(AppState {
        segments: Arc::new(FileSegmentSource::new(&seg_dir)),
        profiles: Arc::clone(&store),
        concurrency: Arc::new(Semaphore::new(4)),
        max_running_time: Duration::from_secs(30),
        route_cache_bytes: 64 * 1024 * 1024,
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: None,
    });
    // Warm once
    rt.block_on(async {
        let r1 = app
            .clone()
            .oneshot(Request::get("/api/profiles").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let r2 = app
            .clone()
            .oneshot(Request::get("/api/segments").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
    });

    {
        let mut group = c.benchmark_group("http_api");
        group.throughput(Throughput::Elements(1));
        group.bench_function("get_profiles", |b| {
            b.iter(|| {
                rt.block_on(async {
                    let resp = app
                        .clone()
                        .oneshot(Request::get("/api/profiles").body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let status = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    std::hint::black_box((status, bytes.len()))
                })
            });
        });

        group.bench_function("get_segments", |b| {
            b.iter(|| {
                rt.block_on(async {
                    let resp = app
                        .clone()
                        .oneshot(Request::get("/api/segments").body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let status = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    std::hint::black_box((status, bytes.len()))
                })
            });
        });
        group.finish();
    }

    // 4. Request param parsing (nogos, nogo shapes, form_urlencoded) split into sub-benchmarks
    let nogos_raw = (0..64)
        .map(|i| {
            format!(
                "{:.4},{:.4},{},{}",
                8.5 + i as f64 * 0.001,
                50.0,
                100 + i,
                i % 5
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    let shapes_raw = (0..16)
        .map(|i| {
            let base = 8.5 + i as f64 * 0.01;
            format!(
                "{base:.4},50.0,{:.4},50.0,{:.4},50.1,{base:.4},50.1,250",
                base + 0.005,
                base + 0.005
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    let form_raw = "lonlats=8.720897%2C50.002515%7C8.723658%2C49.997510&profile=trekking&alternativeidx=0&format=geojson&timode=3&trackname=Morning+Ride+2026&profile%3Aavoid_unsafe=1";

    {
        let mut group = c.benchmark_group("params_parse");
        group.throughput(Throughput::Elements(1));
        group.bench_function("form_urlencoded", |b| {
            b.iter(|| {
                let m = parse_form_urlencoded(std::hint::black_box(form_raw));
                std::hint::black_box(m.len())
            });
        });
        group.throughput(Throughput::Elements(64));
        group.bench_function("nogos_64", |b| {
            b.iter(|| {
                let n = parse_nogos(std::hint::black_box(&nogos_raw)).unwrap();
                std::hint::black_box(n.len())
            });
        });
        group.throughput(Throughput::Elements(16));
        group.bench_function("nogo_shapes_16", |b| {
            b.iter(|| {
                let s = parse_nogo_shapes(std::hint::black_box(&shapes_raw), true).unwrap();
                std::hint::black_box(s.len())
            });
        });
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_node_eval_and_crossing,
    bench_routing,
    bench_server_io_and_cache
);
criterion_main!(benches);

//! Criterion benchmarks for BRouter Rust routing, `.rd5` verification, profile caching,
//! HTTP metadata endpoints, and parameter parsing.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::rd5_diff::write_rd5_container;
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_server::download::verify_rd5_file_strict;
use brouter_server::http::{AppState, build_router};
use brouter_server::params::{parse_form_urlencoded, parse_nogo_shapes, parse_nogos};
use brouter_server::profiles::ProfileStore;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use tokio::sync::Semaphore;
use tower::ServiceExt;

fn bench_routing(c: &mut Criterion) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_bench_{nonce}"));
    let seg_dir = tmp.join("segments");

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

    let mut req = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
        WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
    ]);
    req.format = OutputFormat::GeoJson;

    c.bench_function("route_dreieich_trekking_cached_tiles", |b| {
        b.iter(|| {
            let engine = RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&trekking));
            let out = engine.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    c.bench_function("route_dreieich_trekking_uncached_tiles", |b| {
        b.iter(|| {
            let engine = RoutingEngine::new(Arc::clone(&uncached_source), Arc::clone(&trekking));
            let out = engine.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    c.bench_function("route_dreieich_car_vario_cached", |b| {
        b.iter(|| {
            let engine = RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&car_vario));
            let out = engine.route(&req).expect("route ok");
            std::hint::black_box(out.track.unwrap().distance)
        });
    });

    let mut alt_gpx_req = req.clone();
    alt_gpx_req.alternative_idx = 1;
    alt_gpx_req.format = OutputFormat::Gpx;
    c.bench_function("route_dreieich_trekking_alt1_gpx", |b| {
        b.iter(|| {
            let engine = RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&trekking));
            let out = engine.route(&alt_gpx_req).expect("alt route ok");
            std::hint::black_box(out.formatted.len())
        });
    });

    let expected_distance = {
        let engine = RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&trekking));
        engine
            .route(&req)
            .expect("baseline route ok")
            .track
            .unwrap()
            .distance
    };
    c.bench_function("route_dreieich_trekking_4way_concurrent", |b| {
        b.iter(|| {
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(4);
                for _ in 0..4 {
                    let src = Arc::clone(&cached_source);
                    let prof = Arc::clone(&trekking);
                    let r = &req;
                    handles.push(s.spawn(move || {
                        let engine = RoutingEngine::new(src, prof);
                        engine
                            .route(r)
                            .expect("concurrent route ok")
                            .track
                            .unwrap()
                            .distance
                    }));
                }
                let mut total = 0i32;
                for h in handles {
                    total += h.join().unwrap();
                }
                assert_eq!(total, expected_distance * 4);
                std::hint::black_box(total)
            })
        });
    });

    let _ = fs::remove_dir_all(&tmp);
}

fn bench_server_io_and_cache(c: &mut Criterion) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_server_bench_{nonce}"));
    let seg_dir = tmp.join("segments");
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

    c.bench_function("verify_rd5_file_strict_6400_blocks", |b| {
        b.iter(|| {
            verify_rd5_file_strict(&rd5_path, "E5_N50").expect("strict verify ok");
        });
    });

    // 2. ProfileStore base hit, concurrent hit, unknown-override isolation, and cold singleflight
    let store = Arc::new(
        ProfileStore::new(&lookups_path, &profiles_dir, None, None).expect("profile store"),
    );
    let empty = HashMap::new();
    let trekking_base = store
        .get_compiled("trekking", &empty)
        .expect("warm trekking");

    c.bench_function("profile_store_base_hit_single", |b| {
        b.iter(|| {
            let p = store.get_compiled("trekking", &empty).expect("hit");
            std::hint::black_box(p.way.total_vars)
        });
    });

    c.bench_function("profile_store_base_hit_8t_concurrent", |b| {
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

    let mut unknown_counter = 0u64;
    c.bench_function("profile_store_unknown_override_thrash", |b| {
        b.iter(|| {
            unknown_counter = unknown_counter.wrapping_add(1);
            let mut ov = HashMap::with_capacity(1);
            ov.insert(
                format!("unknown_cachebust_{unknown_counter}"),
                "1".to_owned(),
            );
            let p = store.get_compiled("trekking", &ov).expect("compiled");
            assert!(
                Arc::ptr_eq(&p, &trekking_base),
                "unknown overrides must reuse the cached base profile Arc"
            );
            std::hint::black_box(p.way.total_vars)
        });
    });

    c.bench_function("profile_store_cold_compile_8t_stampede", |b| {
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

    c.bench_function("http_get_api_profiles", |b| {
        b.iter(|| {
            rt.block_on(async {
                let resp = app
                    .clone()
                    .oneshot(Request::get("/api/profiles").body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                std::hint::black_box(bytes.len())
            })
        });
    });

    c.bench_function("http_get_api_segments", |b| {
        b.iter(|| {
            rt.block_on(async {
                let resp = app
                    .clone()
                    .oneshot(Request::get("/api/segments").body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                std::hint::black_box(bytes.len())
            })
        });
    });

    // 4. Request param parsing (nogos, nogo shapes, form_urlencoded)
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

    c.bench_function("params_parse_nogos_shapes_form", |b| {
        b.iter(|| {
            let m = parse_form_urlencoded(std::hint::black_box(form_raw));
            let n = parse_nogos(std::hint::black_box(&nogos_raw)).unwrap();
            let s = parse_nogo_shapes(std::hint::black_box(&shapes_raw), true).unwrap();
            std::hint::black_box((m.len(), n.len(), s.len()))
        });
    });

    let _ = fs::remove_dir_all(&tmp);
}

criterion_group!(benches, bench_routing, bench_server_io_and_cache);
criterion_main!(benches);

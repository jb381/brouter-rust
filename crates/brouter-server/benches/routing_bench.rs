//! Criterion benchmarks for BRouter Rust routing, WayEvaluator, and cached segment access.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use criterion::{Criterion, criterion_group, criterion_main};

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

    for alt_idx in 1u8..=3 {
        let mut alt_req = req.clone();
        alt_req.alternative_idx = alt_idx;

        c.bench_function(
            &format!("route_dreieich_trekking_alt{alt_idx}_cached_tiles"),
            |b| {
                b.iter(|| {
                    let engine =
                        RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&trekking));
                    let out = engine.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );

        c.bench_function(
            &format!("route_dreieich_trekking_alt{alt_idx}_uncached_tiles"),
            |b| {
                b.iter(|| {
                    let engine =
                        RoutingEngine::new(Arc::clone(&uncached_source), Arc::clone(&trekking));
                    let out = engine.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );

        c.bench_function(
            &format!("route_dreieich_car_vario_alt{alt_idx}_cached"),
            |b| {
                b.iter(|| {
                    let engine =
                        RoutingEngine::new(Arc::clone(&cached_source), Arc::clone(&car_vario));
                    let out = engine.route(&alt_req).expect("route ok");
                    std::hint::black_box(out.track.unwrap().distance)
                });
            },
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

criterion_group!(benches, bench_routing);
criterion_main!(benches);

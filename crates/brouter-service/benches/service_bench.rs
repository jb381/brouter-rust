//! Criterion microbenchmarks for hot `brouter-service` paths:
//! request classification, route-cache lookup/hit/miss/eviction through `RouteService`,
//! and cache stats snapshots. No map downloads required.

use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use brouter_core::{EngineMode, OutputFormat, RoutingRequest, WaypointInput};
use brouter_mapaccess::{Result as MapResult, SegmentBounds, SegmentReader, SegmentSource};
use brouter_service::{
    JobClass, JobLimits, ProfileRepository, ProfileStore, RouteCacheLookup, RouteService,
    WorkerPool, classify_point_query, classify_route_request,
};
use brouter_util::RawCoord;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

#[derive(Debug)]
struct FixedRevisionSource {
    bounds: Arc<[SegmentBounds]>,
    revision: u64,
}

impl FixedRevisionSource {
    fn new(revision: u64) -> Self {
        Self {
            bounds: Arc::from(Vec::<SegmentBounds>::new()),
            revision,
        }
    }
}

impl SegmentSource for FixedRevisionSource {
    fn open_segment(&self, _base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        Ok(None)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        Vec::new()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        (Arc::clone(&self.bounds), Some(self.revision))
    }
}

fn direct_request(offset_idx: usize, skip_format: bool, format: OutputFormat) -> RoutingRequest {
    let dlon = (offset_idx % 256) as f64 * 0.0001;
    let dlat = (offset_idx / 256) as f64 * 0.0001;
    let mut from = WaypointInput::from_lon_lat("from", 8.6810 + dlon, 50.1110 + dlat);
    from.is_direct = true;
    let mut to = WaypointInput::from_lon_lat("to", 8.6910 + dlon, 50.1210 + dlat);
    to.is_direct = true;
    let mut req = RoutingRequest::new(vec![from, to]);
    req.format = format;
    req.skip_format = skip_format;
    req
}

fn load_profiles() -> Arc<dyn ProfileRepository> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
    Arc::new(
        ProfileStore::new(&dir.join("lookups.dat"), &dir, None, None)
            .expect("load fixtures/profiles2"),
    )
}

fn make_service(profiles: Arc<dyn ProfileRepository>, cache_bytes: usize) -> RouteService {
    RouteService::new(
        Arc::new(FixedRevisionSource::new(1)),
        profiles,
        WorkerPool::new(1),
        Duration::from_secs(10),
    )
    .with_route_cache_bytes(cache_bytes)
}

fn bench_classify(c: &mut Criterion) {
    let mut group = c.benchmark_group("classify");
    group.throughput(Throughput::Elements(1));

    let short_express = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.72, 50.00),
        WaypointInput::from_lon_lat("to", 8.73, 50.01),
    ]);
    let multi_leg_express = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("w0", 8.720, 50.000),
        WaypointInput::from_lon_lat("w1", 8.725, 50.002),
        WaypointInput::from_lon_lat("w2", 8.730, 50.004),
        WaypointInput::from_lon_lat("w3", 8.735, 50.006),
        WaypointInput::from_lon_lat("w4", 8.740, 50.008),
    ]);
    let long_normal = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.72, 50.00),
        WaypointInput::from_lon_lat("to", 8.87, 50.10),
    ]);
    let mut roundtrip_express =
        RoutingRequest::new(vec![WaypointInput::from_lon_lat("start", 8.72, 50.00)]);
    roundtrip_express.engine_mode = EngineMode::Roundtrip;
    roundtrip_express.roundtrip_distance_m = Some(800.0);
    let mut point_query_express = RoutingRequest::new(
        (0..4)
            .map(|i| {
                WaypointInput::from_coord(
                    format!("p{i}"),
                    RawCoord::from_lon_lat(8.72 + f64::from(i) * 0.001, 50.00),
                )
            })
            .collect(),
    );
    point_query_express.engine_mode = EngineMode::GetElev;

    for (name, req) in [
        ("route_short_express", &short_express),
        ("route_multi_leg_express", &multi_leg_express),
        ("route_long_normal", &long_normal),
        ("route_roundtrip_express", &roundtrip_express),
        ("route_point_query_express", &point_query_express),
    ] {
        group.bench_function(name, |b| b.iter(|| classify_route_request(black_box(req))));
    }
    group.bench_function("point_query_express_3", |b| {
        b.iter(|| classify_point_query(black_box(3)))
    });
    group.bench_function("point_query_normal_10", |b| {
        b.iter(|| classify_point_query(black_box(10)))
    });
    group.finish();
}

fn bench_route_service_cache(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let profiles = load_profiles();
    let overrides = HashMap::new();

    // Pre-warm a generous cache with one direct route.
    let warm = make_service(Arc::clone(&profiles), 4 * 1024 * 1024);
    let mut seed_req = direct_request(0, false, OutputFormat::GeoJson);
    runtime
        .block_on(warm.workers().run(
            JobClass::Normal,
            JobLimits::new(Duration::from_secs(10)),
            std::future::pending(),
            {
                let service = warm.clone();
                let overrides = overrides.clone();
                move |job| service.route(job, "trekking", &overrides, &mut seed_req)
            },
        ))
        .expect("worker ok")
        .expect("route ok");
    assert_eq!(warm.cache_stats().route_entries, 1);

    // Disabled cache service (fast path).
    let disabled = make_service(Arc::clone(&profiles), 0);

    // Tight cache service that forces eviction and order compaction on unique inserts.
    let probe = make_service(Arc::clone(&profiles), 16 * 1024 * 1024);
    for i in 0..8 {
        let mut req = direct_request(i, true, OutputFormat::GeoJson);
        runtime
            .block_on(probe.workers().run(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                {
                    let service = probe.clone();
                    let overrides = overrides.clone();
                    move |job| service.route(job, "trekking", &overrides, &mut req)
                },
            ))
            .expect("worker ok")
            .expect("route ok");
    }
    let avg_entry_bytes = (probe.cache_stats().used_bytes / 8).max(512);
    // Keep budget around ~5 entries so every entry fits under budget/4 while churn forces eviction.
    let tight_budget = avg_entry_bytes * 5;
    let churn = make_service(Arc::clone(&profiles), tight_budget);
    // Confirm churn actually evicts before benchmarking.
    for i in 0..16 {
        let mut req = direct_request(i, true, OutputFormat::GeoJson);
        runtime
            .block_on(churn.workers().run(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                {
                    let service = churn.clone();
                    let overrides = overrides.clone();
                    move |job| service.route(job, "trekking", &overrides, &mut req)
                },
            ))
            .expect("worker ok")
            .expect("route ok");
    }
    assert!(
        churn.cache_stats().evictions > 0,
        "tight budget {tight_budget} must force evictions"
    );

    let hit_geojson = direct_request(0, false, OutputFormat::GeoJson);
    let hit_skip_fmt = direct_request(0, true, OutputFormat::GeoJson);
    let miss_req = direct_request(9_999, true, OutputFormat::GeoJson);

    let mut group = c.benchmark_group("route_service_cache");
    group.throughput(Throughput::Elements(1));

    group.bench_function("lookup_route_cache_hit_geojson", |b| {
        b.iter(|| {
            let res = runtime.block_on(warm.lookup_route_cache(
                black_box("trekking"),
                black_box(&overrides),
                black_box(&hit_geojson),
            ));
            assert!(matches!(res, RouteCacheLookup::Hit(_)));
            res
        })
    });

    group.bench_function("lookup_route_cache_hit_skip_format", |b| {
        b.iter(|| {
            let res = runtime.block_on(warm.lookup_route_cache(
                black_box("trekking"),
                black_box(&overrides),
                black_box(&hit_skip_fmt),
            ));
            assert!(matches!(res, RouteCacheLookup::Hit(_)));
            res
        })
    });

    group.bench_function("lookup_route_cache_miss", |b| {
        b.iter(|| {
            let res = runtime.block_on(warm.lookup_route_cache(
                black_box("trekking"),
                black_box(&overrides),
                black_box(&miss_req),
            ));
            assert!(matches!(res, RouteCacheLookup::Miss(_)));
            res
        })
    });

    group.bench_function("lookup_route_cache_disabled", |b| {
        b.iter(|| {
            runtime.block_on(disabled.lookup_route_cache(
                black_box("trekking"),
                black_box(&overrides),
                black_box(&hit_skip_fmt),
            ))
        })
    });

    group.bench_function("route_insert_evict_churn", |b| {
        let mut idx = 100usize;
        b.iter(|| {
            idx = idx.wrapping_add(1);
            let mut req = direct_request(idx, true, OutputFormat::GeoJson);
            let service = churn.clone();
            let overrides = overrides.clone();
            runtime.block_on(churn.workers().run(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                move |job| service.route(job, "trekking", &overrides, &mut req),
            ))
        })
    });

    group.bench_function("cache_stats_snapshot", |b| {
        b.iter(|| black_box(warm.cache_stats()))
    });

    group.finish();
}

criterion_group!(benches, bench_classify, bench_route_service_cache);
criterion_main!(benches);

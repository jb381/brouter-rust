//! Pure local Criterion benchmarks for `brouter-mcp` request summarization,
//! JSON response serialization, permalink building, Photon response parsing,
//! and the geocode cache (no network I/O).

use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use brouter_core::{
    MessageData, OsmTrack, OutputFormat, PathElement, RouteOutput, TurnInstructionMode, VoiceCmd,
    VoiceHint, VoiceHintList,
};
use brouter_mcp::geocode::{
    DEFAULT_PHOTON_URL, GeocodeCache, GeocodeCacheKey, parse_photon_hits,
};
use brouter_mcp::types::{
    BoundingBox, Coordinate, GeocodeHit, GeocodeRequest, NogoCircleInput, NogoShapeInput,
    build_ui_permalink, summarize_route,
};
use brouter_util::RawCoord;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const WAY_TAGS: &[&str] = &[
    "highway=cycleway surface=asphalt oneway=no",
    "highway=residential surface=paved",
    "highway=tertiary surface=compacted tracktype=grade2",
    "highway=track surface=gravel smoothness=intermediate",
    "highway=path surface=dirt",
];

fn build_track(points: usize, turns: usize) -> OsmTrack {
    let mut track = OsmTrack::new(format!("bench_route_{points}"));
    track.nodes = (0..points)
        .map(|i| {
            let coord = RawCoord::new(
                188_000_000 + (i as i32) * 50,
                140_000_000 + ((i * 13) % 500) as i32,
            );
            let selev = 400 + ((i * 7) % 600) as i16;
            let msg = MessageData {
                linkdist: if i == 0 { 0 } else { 12 },
                linkelevationcost: ((i % 11) as i32) - 5,
                linkturncost: if i % 25 == 0 { 4 } else { 0 },
                linknodecost: if i % 40 == 0 { 2 } else { 0 },
                linkinitcost: 0,
                costfactor: 1.15,
                priorityclassifier: 5,
                classifiermask: 0,
                turnangle: if i % 25 == 0 { 45.0 } else { 0.0 },
                way_key_values: Some(Arc::from(WAY_TAGS[(i / 20) % WAY_TAGS.len()])),
                node_key_values: (i % 97 == 0).then(|| Arc::from("highway=crossing")),
                lon: coord.ilon,
                lat: coord.ilat,
                ele: selev,
                time: i as f32 * 0.4,
                energy: i as f32 * 12.0,
                vmax: 22,
                vmax_explicit: 22,
                vmin: 18,
                vnode0: 0,
                vnode1: 0,
                extra_time: 0,
            };
            PathElement::new(coord, selev, i as i32 * 10, Some(msg))
        })
        .collect();
    track.distance = points as i32 * 12;
    track.ascend = 300;
    track.plain_ascend = 250;
    track.cost = points as i32 * 14;
    track.energy = points as i32 * 1200;

    let mut hints = Vec::with_capacity(turns);
    let commands = [
        VoiceCmd::TurnLeft,
        VoiceCmd::TurnRight,
        VoiceCmd::Continue,
        VoiceCmd::RoundaboutRight,
    ];
    for i in 0..turns {
        let coord = RawCoord::new(
            188_000_000 + (i as i32 * 1000) % 1_000_000,
            140_000_000 + (i as i32 * 500) % 1_000_000,
        );
        let good_way = MessageData {
            linkdist: 120,
            costfactor: 1.1,
            priorityclassifier: 5,
            turnangle: ((i as f32 * 37.0) % 170.0) - 85.0,
            way_key_values: Some(Arc::from(WAY_TAGS[i % WAY_TAGS.len()])),
            time: i as f32 * 3.0,
            energy: i as f32 * 90.0,
            ..Default::default()
        };
        let mut hint = VoiceHint::new(coord, 420, i, good_way);
        hint.cmd = commands[i % commands.len()];
        hint.distance_to_next = 80.0 + ((i as f64 * 41.0) % 450.0);
        hint.angle = if hint.cmd == VoiceCmd::Continue { 0.0 } else { 90.0 };
        hint.roundabout_exit = if hint.cmd == VoiceCmd::RoundaboutRight {
            (i % 3 + 1) as i32
        } else {
            0
        };
        hints.push(hint);
    }
    track.voice_hints = Some(VoiceHintList {
        turn_instruction_mode: TurnInstructionMode::OsmAndStyle,
        transport_mode: 1,
        list: hints,
    });
    track
}

fn build_route_output(points: usize, turns: usize) -> RouteOutput {
    RouteOutput {
        track: Some(build_track(points, turns)),
        formatted: String::new(),
        mime_type: OutputFormat::Gpx.mime_type(false),
        file_name: "bench.gpx".to_owned(),
    }
}

fn bench_summarize_route(c: &mut Criterion) {
    let waypoints = vec![
        Coordinate {
            lon: 8.68,
            lat: 50.11,
            name: Some("Start".to_owned()),
            direct: false,
        },
        Coordinate {
            lon: 8.72,
            lat: 50.07,
            name: Some("Finish".to_owned()),
            direct: false,
        },
    ];
    let nogos = vec![NogoCircleInput {
        lon: 8.70,
        lat: 50.09,
        radius_m: 250.0,
        weight: None,
    }];
    let overrides: HashMap<String, String> = [("avoid_unsafe".to_owned(), "1".to_owned())]
        .into_iter()
        .collect();

    let mut group = c.benchmark_group("summarize_route");
    for (label, points, turns) in [
        ("small_200pt", 200usize, 4usize),
        ("medium_2000pt", 2000, 20),
        ("long_10000pt", 10_000, 60),
    ] {
        let output = build_route_output(points, turns);
        group.throughput(Throughput::Elements(points as u64));
        group.bench_with_input(
            BenchmarkId::new("summarize", label),
            &output,
            |b, output| {
                b.iter_batched(
                    || output.clone(),
                    |out| {
                        let summary = summarize_route(
                            out,
                            "trekking",
                            0,
                            &waypoints,
                            &nogos,
                            &[],
                            &overrides,
                            false,
                            false,
                            30,
                            false,
                            false,
                            Some("https://brouter.courses"),
                        )
                        .expect("summarize_route");
                        black_box(summary.turns.len())
                    },
                    BatchSize::LargeInput,
                );
            },
        );
    }
    group.finish();

    let summary = summarize_route(
        build_route_output(2000, 20),
        "trekking",
        0,
        &waypoints,
        &nogos,
        &[],
        &overrides,
        false,
        false,
        30,
        false,
        false,
        Some("https://brouter.courses"),
    )
    .expect("summary");
    let json = serde_json::to_string(&summary).expect("serialize summary");
    let mut group = c.benchmark_group("serialize_route_summary");
    group.throughput(Throughput::Bytes(json.len() as u64));
    group.bench_function("serde_json_to_string_medium", |b| {
        b.iter(|| {
            let out = serde_json::to_string(black_box(&summary)).expect("serialize");
            black_box(out.len())
        });
    });
    group.finish();
}

fn bench_ui_permalink(c: &mut Criterion) {
    let waypoints: Vec<Coordinate> = (0..20)
        .map(|i| Coordinate {
            lon: 8.5 + i as f64 * 0.01,
            lat: 50.0 + (i % 5) as f64 * 0.005,
            name: Some(format!("wp{i}")),
            direct: i % 7 == 0 && i < 19,
        })
        .collect();
    let nogos: Vec<NogoCircleInput> = (0..50)
        .map(|i| NogoCircleInput {
            lon: 8.55 + i as f64 * 0.002,
            lat: 50.01 + (i % 9) as f64 * 0.002,
            radius_m: 120.0 + (i % 10) as f64 * 25.0,
            weight: None,
        })
        .collect();
    let polygons: Vec<NogoShapeInput> = (0..16)
        .map(|i| {
            let base_lon = 8.6 + i as f64 * 0.01;
            let base_lat = 50.02;
            NogoShapeInput {
                points: (0..8)
                    .map(|k| {
                        let ang = k as f64 * std::f64::consts::TAU / 8.0;
                        Coordinate {
                            lon: base_lon + ang.cos() * 0.002,
                            lat: base_lat + ang.sin() * 0.002,
                            name: None,
                            direct: false,
                        }
                    })
                    .collect(),
                weight: None,
            }
        })
        .collect();
    let overrides: HashMap<String, String> = (0..12)
        .map(|i| (format!("param_{i}"), (i * 3).to_string()))
        .collect();
    let bbox = BoundingBox {
        min_lon: 8.5,
        min_lat: 49.99,
        max_lon: 8.75,
        max_lat: 50.04,
    };
    let expected = build_ui_permalink(
        Some("https://brouter.courses"),
        &waypoints,
        &nogos,
        &polygons,
        "trekking",
        &overrides,
        1,
        false,
        false,
        Some(&bbox),
    );
    assert!(expected.is_some(), "benchmark permalink should be representable");

    let mut group = c.benchmark_group("build_ui_permalink");
    group.throughput(Throughput::Elements(
        (waypoints.len() + nogos.len() + polygons.len() + overrides.len()) as u64,
    ));
    group.bench_function("many_nogos_overrides", |b| {
        b.iter(|| {
            let link = build_ui_permalink(
                Some("https://brouter.courses"),
                black_box(&waypoints),
                black_box(&nogos),
                black_box(&polygons),
                "trekking",
                black_box(&overrides),
                1,
                false,
                false,
                Some(&bbox),
            );
            black_box(link.map_or(0, |s| s.len()))
        });
    });
    group.finish();
}

fn photon_payload() -> Vec<u8> {
    let features: Vec<serde_json::Value> = (0..20)
        .map(|i| {
            serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [8.6 + i as f64 * 0.01, 50.0 + i as f64 * 0.005]
                },
                "properties": {
                    "name": format!("Place {i}"),
                    "street": format!("Main Street {i}"),
                    "housenumber": i.to_string(),
                    "city": "Frankfurt",
                    "state": "Hesse",
                    "country": "Germany",
                    "extent": [8.5, 49.9, 8.8, 50.2]
                }
            })
        })
        .collect();
    let payload = serde_json::json!({
        "type": "FeatureCollection",
        "features": features,
    });
    serde_json::to_vec(&payload).expect("photon payload")
}

fn bench_geocode_pure(c: &mut Criterion) {
    let payload = photon_payload();
    let hits = parse_photon_hits(&payload, 10).expect("parse benchmark payload");
    assert_eq!(hits.len(), 10);
    let sample_hits: Vec<GeocodeHit> = hits.clone();

    {
        let mut group = c.benchmark_group("photon_parse");
        group.throughput(Throughput::Bytes(payload.len() as u64));
        group.bench_function("parse_20_features_limit_10", |b| {
            b.iter(|| {
                let hits =
                    parse_photon_hits(black_box(payload.as_slice()), 10).expect("parse");
                black_box(hits.len())
            });
        });
        group.finish();
    }

    let req = GeocodeRequest {
        query: "frankfurt am main".to_owned(),
        limit: 5,
        bias_lon: Some(8.68),
        bias_lat: Some(50.11),
        lang: Some("de".to_owned()),
    };
    let key = GeocodeCacheKey::from_request(
        "frankfurt am main",
        5,
        &req,
        DEFAULT_PHOTON_URL,
        false,
    );

    {
        let cache = GeocodeCache::with_capacity_and_ttl(256, Duration::from_secs(600));
        for i in 0..64 {
            let query = format!("query_{i}");
            let key = GeocodeCacheKey::from_request(
                &query,
                5,
                &req,
                DEFAULT_PHOTON_URL,
                false,
            );
            cache.store_results(key, "photon", sample_hits.clone());
        }
        let keys: Vec<(GeocodeCacheKey, String)> = (0..64)
            .map(|i| {
                let query = format!("query_{i}");
                (
                    GeocodeCacheKey::from_request(
                        &query,
                        5,
                        &req,
                        DEFAULT_PHOTON_URL,
                        false,
                    ),
                    query,
                )
            })
            .collect();
        let mut group = c.benchmark_group("geocode_cache_hit");
        group.throughput(Throughput::Elements(keys.len() as u64));
        group.bench_function("lookup_64_warm_entries", |b| {
            b.iter(|| {
                let mut total = 0usize;
                for (key, query) in &keys {
                    if let Some(resp) = cache.lookup_response(black_box(key), query) {
                        total += resp.results.len();
                    }
                }
                black_box(total)
            });
        });
        group.finish();
    }

    {
        let cache = GeocodeCache::with_capacity_and_ttl(32, Duration::from_secs(600));
        let keys: Vec<GeocodeCacheKey> = (0..128)
            .map(|i| {
                let query = format!("evict_query_{i}");
                GeocodeCacheKey::from_request(
                    &query,
                    5,
                    &req,
                    DEFAULT_PHOTON_URL,
                    false,
                )
            })
            .collect();
        for key in keys.iter().take(32) {
            cache.store_results(key.clone(), "photon", sample_hits.clone());
        }
        let mut group = c.benchmark_group("geocode_cache_evict");
        group.throughput(Throughput::Elements(keys.len() as u64));
        group.bench_function("insert_128_capacity_32", |b| {
            b.iter(|| {
                for key in &keys {
                    cache.store_results(key.clone(), "photon", sample_hits.clone());
                }
                black_box(cache.lookup_response(black_box(&key), "frankfurt am main").is_some())
            });
        });
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_summarize_route,
    bench_ui_permalink,
    bench_geocode_pure
);
criterion_main!(benches);

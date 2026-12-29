//! Criterion microbenchmarks for `brouter-core` hot paths:
//! track formatters, voice-hint generation, track post-processing, routing config,
//! nogo-list lifecycle, and climb detection.

use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brouter_core::climbs::detect_climbs;
use brouter_core::config::SearchContext;
use brouter_core::voice_hints::process_voice_hints;
use brouter_core::{
    MessageData, NogoArea, OsmTrack, OutputFormat, PathElement, RoutingConfig, RoutingRequest,
    TurnInstructionMode, WaypointInput, format_track,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_util::RawCoord;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const WAY_TAGS: &[&str] = &[
    "highway=cycleway surface=asphalt oneway=no",
    "highway=residential surface=paved",
    "highway=tertiary surface=compacted tracktype=grade2",
    "highway=track surface=gravel smoothness=intermediate",
    "highway=path surface=dirt",
];

fn make_track(points: usize, with_detours: bool) -> OsmTrack {
    let mut track = OsmTrack::new(format!("bench_track_{points}"));
    let mut nodes = Vec::with_capacity(points);
    for i in 0..points {
        let coord = RawCoord::new(
            188_000_000 + (i as i32) * 35,
            140_000_000 + ((i as i32 * 11) % 700) - 350,
        );
        let selev = 400 + ((i as i32 * 3) % 500) as i16;
        let turnangle = if i > 0 && i % 40 == 0 {
            if (i / 40) % 2 == 0 { 90.0 } else { -90.0 }
        } else {
            0.0
        };
        let msg = MessageData {
            linkdist: if i == 0 { 0 } else { 12 },
            linkelevationcost: ((i % 11) as i32) - 5,
            linkturncost: if i % 40 == 0 { 4 } else { 0 },
            linknodecost: if i % 73 == 0 { 2 } else { 0 },
            linkinitcost: 0,
            costfactor: 1.1,
            priorityclassifier: 5,
            classifiermask: if i % 160 == 0 { 4 } else { 0 },
            turnangle,
            way_key_values: Some(Arc::from(WAY_TAGS[(i / 30) % WAY_TAGS.len()])),
            node_key_values: (i % 113 == 0).then(|| Arc::from("highway=crossing")),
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
        nodes.push(PathElement::new(coord, selev, i as i32 * 10, Some(msg)));
    }

    if with_detours {
        for i in (40..points).step_by(40) {
            let key = nodes[i - 1].coord.pack_id();
            track.detour_map.insert(
                key,
                vec![MessageData {
                    linkdist: 100,
                    priorityclassifier: 5,
                    turnangle: 0.0,
                    costfactor: 1.0,
                    ..Default::default()
                }],
            );
        }
    }

    track.distance = points as i32 * 12;
    track.ascend = 500;
    track.plain_ascend = 420;
    track.cost = points as i32 * 14;
    track.energy = points as i32 * 1200;
    track.nodes = nodes;
    track
}

fn build_formatted_track(points: usize) -> OsmTrack {
    let mut track = make_track(points, true);
    process_voice_hints(
        &mut track,
        TurnInstructionMode::OsmAndStyle,
        true,
        40.0,
        false,
        true,
    );
    assert!(
        track
            .voice_hints
            .as_ref()
            .is_some_and(|v| !v.list.is_empty()),
        "expected realistic voice hints for formatter benchmark"
    );
    track
}

fn bench_formatters(c: &mut Criterion) {
    let mut group = c.benchmark_group("format_track");
    for &(points, label) in &[(1_000usize, "1k"), (5_000, "5k")] {
        let track = build_formatted_track(points);
        let formats = [
            ("gpx", OutputFormat::Gpx),
            ("geojson", OutputFormat::GeoJson),
            ("kml", OutputFormat::Kml),
            ("csv", OutputFormat::Csv),
        ];
        for (fmt_name, format) in formats {
            let bytes = format_track(&track, format).len() as u64;
            group.throughput(Throughput::Bytes(bytes));
            group.bench_function(BenchmarkId::new(label, fmt_name), |b| {
                b.iter(|| black_box(format_track(black_box(&track), format).len()));
            });
        }
    }
    group.finish();
}

fn bench_voice_hints(c: &mut Criterion) {
    let template = make_track(1_000, true);
    let modes = [
        ("none", TurnInstructionMode::None),
        ("auto_choose", TurnInstructionMode::AutoChoose),
        ("locus_style", TurnInstructionMode::LocusStyle),
        ("osmand_style", TurnInstructionMode::OsmAndStyle),
        ("comment_style", TurnInstructionMode::CommentStyle),
        ("gpsies_style", TurnInstructionMode::GpsiesStyle),
    ];
    let mut group = c.benchmark_group("voice_hints");
    group.throughput(Throughput::Elements(template.nodes.len() as u64));
    for (label, mode) in modes {
        group.bench_function(label, |b| {
            b.iter_batched(
                || template.clone(),
                |mut track| {
                    process_voice_hints(&mut track, mode, true, 40.0, false, true);
                    black_box(track.voice_hints.map_or(0, |v| v.list.len()))
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

fn bench_track_ops(c: &mut Criterion) {
    {
        let base = make_track(500, false);
        let mut seg = make_track(500, false);
        if let (Some(first), Some(last)) = (seg.nodes.first_mut(), base.nodes.last()) {
            first.coord = last.coord;
        }
        let mut group = c.benchmark_group("track_ops");
        group.throughput(Throughput::Elements((base.nodes.len() + seg.nodes.len()) as u64));
        group.bench_function("append_track_500plus500", |b| {
            b.iter_batched(
                || (base.clone(), seg.clone()),
                |(mut base, seg)| {
                    base.append_track(seg);
                    black_box((base.nodes.len(), base.cost))
                },
                BatchSize::LargeInput,
            );
        });
        group.finish();
    }

    {
        let mut gapped = make_track(2_000, false);
        for start in (100..1_500).step_by(97) {
            let end = (start + 8).min(gapped.nodes.len());
            for node in &mut gapped.nodes[start..end] {
                node.selev = i16::MIN;
                if let Some(msg) = node.message.as_mut() {
                    msg.ele = i16::MIN;
                }
            }
        }
        let mut group = c.benchmark_group("track_ops");
        group.throughput(Throughput::Elements(gapped.nodes.len() as u64));
        group.bench_function("post_elevation_check_2k", |b| {
            b.iter_batched(
                || gapped.clone(),
                |mut track| {
                    track.post_elevation_check();
                    black_box(track.nodes[900].selev)
                },
                BatchSize::LargeInput,
            );
        });
        group.finish();
    }

    {
        let track = make_track(2_000, false);
        let mut group = c.benchmark_group("track_ops");
        group.throughput(Throughput::Elements(track.nodes.len() as u64));
        group.bench_function("recalc_stats_with_filter_2k", |b| {
            b.iter_batched(
                || track.clone(),
                |mut t| {
                    t.recalc_stats_with_filter(|coord| ((coord.ilon % 97) as f64) * 0.01);
                    black_box((t.distance, t.ascend))
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("aggregate_messages_2k", |b| {
            b.iter(|| {
                let rows = black_box(&track).aggregate_messages();
                black_box(rows.len())
            });
        });
        group.finish();
    }
}

fn load_profile() -> (Arc<LookupMetadata>, Arc<CompiledProfile>) {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
    let lookups = Arc::new(
        LookupMetadata::from_file(base.join("lookups.dat")).expect("load lookups.dat"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            base.join("trekking.brf"),
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("load trekking.brf"),
    );
    (lookups, profile)
}

fn bench_config_and_nogos(c: &mut Criterion) {
    let (_, profile) = load_profile();
    let req = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.68, 50.11),
        WaypointInput::from_lon_lat("to", 8.72, 50.07),
    ]);

    {
        let mut group = c.benchmark_group("routing_config");
        group.throughput(Throughput::Elements(1));
        group.bench_function("from_profile_trekking", |b| {
            b.iter(|| {
                let cfg = RoutingConfig::from_profile(black_box(&profile), black_box(&req));
                black_box((cfg.car_mode, cfg.turn_instruction_mode, cfg.max_speed))
            });
        });
        group.finish();
    }

    {
        let base_lon = 188_500_000i32;
        let base_lat = 140_000_000i32;
        let mut nogos = Vec::with_capacity(100);
        for i in 0..50i32 {
            let center = RawCoord::new(base_lon + i * 2_000, base_lat + (i % 7) * 3_000);
            nogos.push(NogoArea::circle(
                format!("circle_{i}"),
                center,
                250.0,
                (i % 2 == 0).then_some(5.0),
            ));
        }
        for i in 0..50i32 {
            let cx = base_lon + i * 1_900;
            let cy = base_lat + (i % 5) * 4_100;
            let pts: Vec<RawCoord> = (0..16)
                .map(|k| {
                    let ang = k as f64 * std::f64::consts::TAU / 16.0;
                    RawCoord::new(
                        cx + (ang.cos() * 1_800.0).round() as i32,
                        cy + (ang.sin() * 1_800.0).round() as i32,
                    )
                })
                .collect();
            nogos.push(NogoArea::polygon(
                format!("poly_{i}"),
                pts,
                true,
                (i % 3 == 0).then_some(8.0),
            ));
        }
        let cfg = RoutingConfig::from_profile(&profile, &req);
        let mut ctx = SearchContext::new(Arc::clone(&profile), cfg, nogos, None);
        let waypoints = [
            RawCoord::new(base_lon + 1_200, base_lat + 2_100),
            RawCoord::new(base_lon + 2_200, base_lat + 3_300),
        ];

        let mut group = c.benchmark_group("nogo_list");
        group.throughput(Throughput::Elements(100));
        group.bench_function("clean_nogo_list_100_2wp", |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let start = Instant::now();
                    ctx.clean_nogo_list(black_box(&waypoints));
                    total += start.elapsed();
                    ctx.restore_nogo_list();
                }
                total
            });
        });
        group.bench_function("restore_nogo_list_100", |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    ctx.clean_nogo_list(&waypoints);
                    let start = Instant::now();
                    ctx.restore_nogo_list();
                    total += start.elapsed();
                }
                total
            });
        });
        group.finish();
    }
}

fn bench_detect_climbs(c: &mut Criterion) {
    let mut profile = Vec::with_capacity(10_000);
    let mut elev = 200.0f64;
    for i in 0..10_000usize {
        let dist = i as f64 * 20.0;
        if (1_000..3_000).contains(&i) {
            elev += 0.9;
        } else if (4_000..7_000).contains(&i) {
            elev += 0.35;
        } else if i > 7_000 {
            elev -= 0.4;
        }
        profile.push((dist, Some(elev + (i % 7) as f64 * 0.05)));
    }

    let mut group = c.benchmark_group("climbs");
    group.throughput(Throughput::Elements(profile.len() as u64));
    group.bench_function("detect_climbs_10k_samples", |b| {
        b.iter(|| {
            let climbs = detect_climbs(black_box(profile.as_slice()).iter().copied());
            black_box(climbs.len())
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_formatters,
    bench_voice_hints,
    bench_track_ops,
    bench_config_and_nogos,
    bench_detect_climbs
);
criterion_main!(benches);

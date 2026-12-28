//! Criterion benchmarks for BRouter Rust routing, WayEvaluator, and cached segment access.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_codec::MicroCacheBuilder;
use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata, NodeEvaluator};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::{
    FileSegmentSource, MemorySegmentSource, SegmentSource, rd5_diff::write_rd5_container,
};
use brouter_util::RawCoord;
use criterion::{Criterion, criterion_group, criterion_main};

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

    // 1. Trekking node evaluation (pure context: !uses_foreign_vars)
    {
        let mut eval = NodeEvaluator::new(Arc::clone(&trekking));
        c.bench_function("node_eval_trekking_uncached_batch8", |b| {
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
        c.bench_function("node_eval_trekking_cached_bytes_batch8", |b| {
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
        c.bench_function("node_eval_trekking_cached_by_id_batch8", |b| {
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
        c.bench_function("node_eval_car_vario_uncached_batch8", |b| {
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
        c.bench_function("node_eval_car_vario_cached_by_id_batch8", |b| {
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

    // 3. Bike crossing class lookup: legacy string alloc vs zero-alloc varbits scan
    {
        let crossing_lookup = lookups
            .node
            .resolve_crossing_class_lookup()
            .expect("crossing lookup");
        c.bench_function("crossing_lookup_legacy_string_batch8", |b| {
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
        c.bench_function("crossing_lookup_zero_alloc_batch8", |b| {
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
    (source, request)
}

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
    let route_urban = |profile: &Arc<CompiledProfile>| {
        RoutingEngine::new(Arc::clone(&urban_source), Arc::clone(profile))
            .route(&urban_req)
            .expect("urban route")
            .track
            .expect("urban track")
    };
    assert!(route_urban(&trekking_crossing).cost > route_urban(&trekking).cost);
    c.bench_function("route_urban_trekking_crossing", |b| {
        b.iter(|| std::hint::black_box(route_urban(&trekking_crossing).distance));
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

criterion_group!(benches, bench_node_eval_and_crossing, bench_routing);
criterion_main!(benches);

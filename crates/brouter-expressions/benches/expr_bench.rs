//! Criterion benchmarks for `brouter-expressions`: profile compilation, uncached & cached
//! `WayEvaluator`, `NodeEvaluator`, and `LookupTable` hot paths.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;

use brouter_codec::TagValueValidator;
use brouter_expressions::{
    CompiledProfile, LookupMetadata, LookupTable, NodeEvaluator, WayEvaluator,
};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const PROFILES: [&str; 7] = [
    "trekking",
    "car-vario",
    "tretvieh",
    "vibepacking",
    "gravel",
    "mtb",
    "fastbike",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn load_all_profile_sources(root: &std::path::Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let dir = fs::read_dir(root.join("fixtures/profiles2")).expect("read profiles2 dir");
    for entry in dir {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("brf") {
            let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
            let src = fs::read_to_string(&path).expect("read .brf");
            out.push((name, src));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn build_way_corpus(table: &LookupTable) -> Vec<Vec<u8>> {
    let highways = [
        "cycleway",
        "residential",
        "tertiary",
        "secondary",
        "primary",
        "track",
        "path",
        "service",
        "unclassified",
        "footway",
        "living_street",
        "motorway",
    ];
    let surfaces: &[Option<&str>] = &[
        None,
        Some("asphalt"),
        Some("paved"),
        Some("compacted"),
        Some("gravel"),
        Some("cobblestone"),
        Some("dirt"),
        Some("sand"),
    ];
    let extras: &[&[(&str, &str)]] = &[
        &[],
        &[("oneway", "yes")],
        &[("bicycle", "designated"), ("lit", "yes")],
        &[("tracktype", "grade2"), ("smoothness", "intermediate")],
        &[("maxspeed", "50"), ("estimated_traffic_class", "4")],
        &[("bridge", "yes"), ("cycleway", "lane")],
        &[("junction", "roundabout"), ("maxspeed", "30")],
        &[("bicycle", "no"), ("foot", "yes")],
    ];

    let mut seen = HashSet::new();
    let mut corpus = Vec::with_capacity(512);
    let mut ld = table.new_lookup_data();

    for (hi, &hw) in highways.iter().enumerate() {
        for (si, &surf) in surfaces.iter().enumerate() {
            for (ei, &extra) in extras.iter().enumerate() {
                // Stride to get ~384 diverse realistic tag combinations
                if (hi + si + ei) % 2 != 0 {
                    continue;
                }
                ld.fill(0);
                table.add_tag_to_data("highway", hw, &mut ld);
                if let Some(s) = surf {
                    table.add_tag_to_data("surface", s, &mut ld);
                }
                for &(k, v) in extra {
                    table.add_tag_to_data(k, v, &mut ld);
                }
                if let Some(enc) = table.encode(&ld)
                    && seen.insert(enc.clone())
                {
                    corpus.push(enc);
                }
            }
        }
    }
    corpus
}

fn build_node_corpus(table: &LookupTable) -> Vec<Vec<u8>> {
    let tag_sets: &[&[(&str, &str)]] = &[
        &[("highway", "traffic_signals")],
        &[("highway", "crossing")],
        &[("highway", "stop")],
        &[("highway", "give_way")],
        &[("highway", "bus_stop")],
        &[("highway", "elevator")],
        &[("barrier", "gate")],
        &[("barrier", "bollard")],
        &[("barrier", "cycle_barrier")],
        &[("barrier", "lift_gate")],
        &[("barrier", "stile")],
        &[("barrier", "block")],
        &[("barrier", "gate"), ("bicycle", "yes")],
        &[("barrier", "gate"), ("bicycle", "no")],
        &[("barrier", "bollard"), ("foot", "yes")],
        &[("railway", "level_crossing")],
        &[("ford", "yes")],
        &[("traffic_calming", "bump")],
        &[("highway", "crossing"), ("bicycle", "designated")],
        &[
            ("highway", "traffic_signals"),
            ("crossing", "traffic_signals"),
        ],
    ];

    let mut corpus = Vec::with_capacity(tag_sets.len() + 1);
    corpus.push(Vec::new());
    let mut ld = table.new_lookup_data();
    for tags in tag_sets {
        ld.fill(0);
        for &(k, v) in *tags {
            table.add_tag_to_data(k, v, &mut ld);
        }
        if let Some(enc) = table.encode(&ld) {
            corpus.push(enc);
        }
    }
    corpus
}

fn bench_compile(c: &mut Criterion) {
    let root = repo_root();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let all_profiles = load_all_profile_sources(&root);
    let empty = HashMap::new();

    let mut group = c.benchmark_group("compile");
    group.throughput(Throughput::Elements(all_profiles.len() as u64));
    group.bench_function("all_profiles", |b| {
        b.iter(|| {
            let mut total_vars = 0usize;
            for (name, src) in &all_profiles {
                let p = CompiledProfile::compile(name, src, Arc::clone(&lookups), &empty, false)
                    .expect("compile ok");
                total_vars += p.way.total_vars + p.node.total_vars;
            }
            black_box(total_vars)
        });
    });

    for target in PROFILES {
        let (_, src) = all_profiles
            .iter()
            .find(|(n, _)| n == target)
            .unwrap_or_else(|| panic!("profile {target} present"));
        group.throughput(Throughput::Elements(1));
        group.bench_function(target, |b| {
            b.iter(|| {
                let p = CompiledProfile::compile(target, src, Arc::clone(&lookups), &empty, false)
                    .expect("compile ok");
                black_box(p.way.total_vars)
            });
        });
    }
    group.finish();
}

fn bench_way_eval_uncached(c: &mut Criterion) {
    let root = repo_root();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let corpus = build_way_corpus(&lookups.way);
    let empty = HashMap::new();

    let mut group = c.benchmark_group("way_eval_uncached");
    group.throughput(Throughput::Elements(corpus.len() as u64));

    for target in PROFILES {
        let profile = Arc::new(
            CompiledProfile::from_file(
                root.join(format!("fixtures/profiles2/{target}.brf")),
                Arc::clone(&lookups),
                &empty,
            )
            .expect("compile profile"),
        );
        group.bench_function(target, |b| {
            // A cloned profile starts with an empty shared way cache; an `Arc` clone would not.
            b.iter_batched_ref(
                || WayEvaluator::new(Arc::new(CompiledProfile::clone(&profile))),
                |ev| {
                    let mut sum = 0.0f32;
                    for ab in &corpus {
                        let wb = ev.evaluate(false, ab);
                        sum += wb.cost_factor;
                    }
                    black_box(sum)
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_way_eval_cached(c: &mut Criterion) {
    let root = repo_root();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let corpus = build_way_corpus(&lookups.way);
    let empty = HashMap::new();
    let profile = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/trekking.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("trekking"),
    );

    let mut ev = WayEvaluator::new(Arc::clone(&profile));
    let mut unified_keys = Vec::with_capacity(corpus.len());
    for (i, ab) in corpus.iter().enumerate() {
        let u = ev.unify(ab);
        let _ = ev.evaluate_by_id(false, 1, Some(i as u32), &u);
        unified_keys.push(u);
    }
    let cloned_keys: Vec<Vec<u8>> = corpus.clone();

    let mut group = c.benchmark_group("way_eval_cached");
    group.throughput(Throughput::Elements(corpus.len() as u64));

    group.bench_function("evaluate_ptr_hit", |b| {
        b.iter(|| {
            let mut sum = 0.0f32;
            for (i, key) in unified_keys.iter().enumerate() {
                sum += ev.evaluate((i & 1) != 0, key).cost_factor;
            }
            black_box(sum)
        });
    });

    group.bench_function("evaluate_bytes_hit", |b| {
        b.iter(|| {
            let mut sum = 0.0f32;
            for (i, key) in cloned_keys.iter().enumerate() {
                sum += ev.evaluate((i & 1) != 0, key).cost_factor;
            }
            black_box(sum)
        });
    });

    group.bench_function("evaluate_by_id_hit", |b| {
        b.iter(|| {
            let mut sum = 0.0f32;
            for (i, key) in unified_keys.iter().enumerate() {
                sum += ev
                    .evaluate_by_id((i & 1) != 0, 1, Some(i as u32), key)
                    .cost_factor;
            }
            black_box(sum)
        });
    });

    let mut arena_gen = 2usize;
    group.bench_function("evaluate_by_id_miss_to_ptr_hit", |b| {
        b.iter(|| {
            arena_gen = arena_gen.wrapping_add(1);
            let mut sum = 0.0f32;
            for (i, key) in unified_keys.iter().enumerate() {
                sum += ev
                    .evaluate_by_id((i & 1) != 0, arena_gen, Some(i as u32), key)
                    .cost_factor;
            }
            black_box(sum)
        });
    });

    group.finish();
}

fn bench_node_eval(c: &mut Criterion) {
    let root = repo_root();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let node_corpus = build_node_corpus(&lookups.node);
    let empty = HashMap::new();

    let mut group = c.benchmark_group("node_eval");
    group.throughput(Throughput::Elements((node_corpus.len() * 2) as u64));

    for target in PROFILES {
        let profile = Arc::new(
            CompiledProfile::from_file(
                root.join(format!("fixtures/profiles2/{target}.brf")),
                Arc::clone(&lookups),
                &empty,
            )
            .expect("profile"),
        );
        let mut way_ev = WayEvaluator::new(Arc::clone(&profile));
        let mut ld = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "primary", &mut ld);
        let way_ab = lookups.way.encode(&ld).unwrap();
        let _ = way_ev.evaluate(false, &way_ab);

        let mut node_ev_cached = NodeEvaluator::new(Arc::clone(&profile));
        group.bench_function(BenchmarkId::new(target, "cached"), |b| {
            b.iter(|| {
                let mut sum = 0.0f32;
                let way_out = way_ev.current_outputs();
                for ab in &node_corpus {
                    sum += node_ev_cached.evaluate(false, ab, Some(way_out)).initial_cost;
                    sum += node_ev_cached.evaluate(true, ab, Some(way_out)).initial_cost;
                }
                black_box(sum)
            });
        });

        let mut node_ev_uncached = NodeEvaluator::new(Arc::clone(&profile));
        group.bench_function(BenchmarkId::new(target, "uncached_evaluate_uncached"), |b| {
            b.iter(|| {
                let mut sum = 0.0f32;
                let way_out = way_ev.current_outputs();
                for ab in &node_corpus {
                    sum += node_ev_uncached
                        .evaluate_uncached(false, ab, Some(way_out))
                        .initial_cost;
                    sum += node_ev_uncached
                        .evaluate_uncached(true, ab, Some(way_out))
                        .initial_cost;
                }
                black_box(sum)
            });
        });
    }
    group.finish();
}

fn bench_lookup(c: &mut Criterion) {
    let root = repo_root();
    let lookups =
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups");
    let test_lookups =
        LookupMetadata::from_file(root.join("fixtures/expressions/lookups_test.dat"))
            .expect("lookups_test");
    let way_corpus = build_way_corpus(&lookups.way);

    let mut group = c.benchmark_group("lookup");

    group.throughput(Throughput::Elements(way_corpus.len() as u64));
    group.bench_function("decode_way_corpus", |b| {
        let mut ld = lookups.way.new_lookup_data();
        b.iter(|| {
            let mut sum = 0i64;
            for ab in &way_corpus {
                lookups.way.decode(&mut ld, false, ab);
                sum += i64::from(ld[1]);
            }
            black_box(sum)
        });
    });

    let normal_tags = [
        ("highway", "cycleway"),
        ("surface", "asphalt"),
        ("oneway", "yes"),
        ("tracktype", "grade2"),
        ("smoothness", "intermediate"),
        ("maxspeed", "50"),
        ("bicycle", "designated"),
        ("name", "Main Street"),
    ];
    group.throughput(Throughput::Elements(normal_tags.len() as u64));
    group.bench_function("add_tag_normal", |b| {
        let mut ld = lookups.way.new_lookup_data();
        b.iter(|| {
            ld.fill(0);
            for &(k, v) in &normal_tags {
                lookups.way.add_tag_to_data(k, v, &mut ld);
            }
            black_box(ld[1])
        });
    });

    let wildcard_tags = [
        ("maxheight", "3.5"),
        ("maxheight", "3.5 m"),
        ("maxheight", "12'6\""),
        ("maxweight", "3.5 t"),
        ("maxweight", "3500 kg"),
        ("depth", "150 cm"),
        ("maxdraft", "2.1"),
        ("maxdraft", "4.20"),
    ];
    group.throughput(Throughput::Elements(wildcard_tags.len() as u64));
    group.bench_function("add_tag_numeric_wildcard", |b| {
        let mut ld = test_lookups.way.new_lookup_data();
        b.iter(|| {
            ld.fill(0);
            for &(k, v) in &wildcard_tags {
                test_lookups.way.add_tag_to_data(k, v, &mut ld);
            }
            black_box(ld[1])
        });
    });

    let desc_sample = &way_corpus[..way_corpus.len().min(64)];
    group.throughput(Throughput::Elements(desc_sample.len() as u64));
    group.bench_function("key_value_description", |b| {
        b.iter(|| {
            let mut total = 0usize;
            for ab in desc_sample {
                total += lookups.way.key_value_description(false, ab).len();
            }
            black_box(total)
        });
    });

    let mut encode_ld = lookups.way.new_lookup_data();
    for &(k, v) in &normal_tags {
        lookups.way.add_tag_to_data(k, v, &mut encode_ld);
    }
    group.throughput(Throughput::Elements(normal_tags.len() as u64));
    group.bench_function("encode_normal_tags", |b| {
        b.iter(|| {
            let encoded = lookups.way.encode(black_box(&encode_ld));
            black_box(encoded.map_or(0, |v| v.len()))
        });
    });

    let highway_key = lookups.way.name_idx("highway").expect("highway lookup key");
    group.throughput(Throughput::Elements(way_corpus.len() as u64));
    group.bench_function("decode_single_value_highway", |b| {
        b.iter(|| {
            let mut sum = 0i64;
            for ab in &way_corpus {
                sum += i64::from(lookups.way.decode_single_value(highway_key, ab));
            }
            black_box(sum)
        });
    });

    group.throughput(Throughput::Elements(1));
    group.bench_function("resolve_crossing_class_lookup", |b| {
        b.iter(|| black_box(black_box(&lookups.node).resolve_crossing_class_lookup()));
    });

    group.finish();
}

fn bench_program_execute(c: &mut Criterion) {
    let root = repo_root();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let empty = HashMap::new();
    let profile = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/trekking.brf"),
            Arc::clone(&lookups),
            &empty,
        )
        .expect("trekking"),
    );

    let way_corpus = build_way_corpus(&lookups.way);
    let way_sample = &way_corpus[..way_corpus.len().min(64)];
    let way_lookup_data: Vec<Vec<i32>> = way_sample
        .iter()
        .map(|ab| {
            let mut ld = lookups.way.new_lookup_data();
            lookups.way.decode(&mut ld, false, ab);
            ld
        })
        .collect();
    let node_corpus = build_node_corpus(&lookups.node);
    let node_lookup_data: Vec<Vec<i32>> = node_corpus
        .iter()
        .map(|ab| {
            let mut ld = lookups.node.new_lookup_data();
            lookups.node.decode(&mut ld, false, ab);
            ld
        })
        .collect();

    let mut group = c.benchmark_group("program_execute");

    group.throughput(Throughput::Elements(way_lookup_data.len() as u64));
    let way_program = &profile.way.program;
    let mut way_vars = vec![0.0f32; profile.way.total_vars];
    way_vars[..profile.way.initial_global_vars.len()]
        .copy_from_slice(&profile.way.initial_global_vars);
    let mut way_scratch = Vec::new();
    group.bench_function("way_program_execute_batch64", |b| {
        b.iter(|| {
            let mut acc = 0.0f32;
            for ld in &way_lookup_data {
                way_program.execute(
                    &mut way_vars,
                    black_box(ld),
                    &lookups.way,
                    None,
                    &mut way_scratch,
                );
                acc += way_vars[0];
            }
            black_box(acc)
        });
    });

    group.throughput(Throughput::Elements(node_lookup_data.len() as u64));
    let node_program = &profile.node.program;
    let mut node_vars = vec![0.0f32; profile.node.total_vars];
    node_vars[..profile.node.initial_global_vars.len()]
        .copy_from_slice(&profile.node.initial_global_vars);
    let mut node_scratch = Vec::new();
    group.bench_function("node_program_execute_batch", |b| {
        b.iter(|| {
            let mut acc = 0.0f32;
            for ld in &node_lookup_data {
                node_program.execute(
                    &mut node_vars,
                    black_box(ld),
                    &lookups.node,
                    None,
                    &mut node_scratch,
                );
                acc += node_vars[0];
            }
            black_box(acc)
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_compile,
    bench_way_eval_uncached,
    bench_way_eval_cached,
    bench_node_eval,
    bench_lookup,
    bench_program_execute
);
criterion_main!(benches);

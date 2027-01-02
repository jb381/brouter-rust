//! Criterion microbenchmarks for `brouter-codec` hot paths:
//! MicroCache2 build/encode/decode and delta operations, Morton ID conversion,
//! `StatBitReader`/`StatBitWriter`, `NoisyDiffCoder`, and `TagValueCoder`.

use std::hint::black_box;

use brouter_codec::{
    MicroCache, MicroCacheBuilder, NoisyDiffDecoder, NoisyDiffEncoder, StatBitReader, StatBitWriter,
    TagValueDecoder, TagValueEncoder, expand_morton, shrink_morton,
};
use brouter_util::{BitReader, BitWriter, RawCoord};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const DIVISOR: i32 = 32;
const CELL_SIZE: i32 = 1_000_000 / DIVISOR;
const LON_IDX: i32 = 188 * DIVISOR + 5;
const LAT_IDX: i32 = 140 * DIVISOR + 5;
const BASE_LON: i32 = LON_IDX * CELL_SIZE + 200;
const BASE_LAT: i32 = LAT_IDX * CELL_SIZE + 200;
const GRID_SIDE: usize = 20;
const NODE_COUNT: usize = GRID_SIDE * GRID_SIDE;

fn make_way_tags(seed: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.encode_var_bits(1);
    w.encode_var_bits(2 + (seed % 5));
    w.encode_var_bits(0);
    w.finish()
}

fn make_node_tags(seed: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.encode_var_bits(1 + (seed % 3));
    w.encode_var_bits(2);
    w.encode_var_bits(0);
    w.finish()
}

fn grid_coords() -> Vec<RawCoord> {
    (0..NODE_COUNT)
        .map(|i| {
            let col = (i % GRID_SIDE) as i32;
            let row = (i / GRID_SIDE) as i32;
            RawCoord::new(BASE_LON + col * 1_500, BASE_LAT + row * 1_500)
        })
        .collect()
}

fn sorted_nodes() -> Vec<(u32, RawCoord)> {
    let builder = MicroCacheBuilder::new(LON_IDX, LAT_IDX, DIVISOR);
    let mut nodes: Vec<(u32, RawCoord)> = grid_coords()
        .into_iter()
        .map(|c| (builder.shrink_id(c.pack_id()), c))
        .collect();
    nodes.sort_unstable_by_key(|&(id, _)| id);
    nodes
}

struct PreparedNode {
    coord: RawCoord,
    col: i32,
    row: i32,
    elev: i16,
    node_tags: Option<Vec<u8>>,
    way_tags: Vec<u8>,
}

fn prepare_nodes(nodes: &[(u32, RawCoord)], churn_percent: u32, variant: u16) -> Vec<PreparedNode> {
    let churn_count = nodes.len() * churn_percent as usize / 100;
    let churn_start = nodes.len().saturating_sub(churn_count);

    nodes
        .iter()
        .enumerate()
        .map(|(idx, &(_, coord))| {
            let col = (coord.ilon - BASE_LON) / 1_500;
            let row = (coord.ilat - BASE_LAT) / 1_500;
            let changed = idx >= churn_start && churn_percent > 0;
            let elev =
                (400 + (col + row) * 7 + if changed { variant as i32 * 11 } else { 0 }) as i16;
            let seed = (idx as u32) + if changed { u32::from(variant) * 31 } else { 0 };
            let node_tags = (idx % 7 == 0).then(|| make_node_tags(seed));
            let way_tags = make_way_tags(seed);
            PreparedNode {
                coord,
                col,
                row,
                elev,
                node_tags,
                way_tags,
            }
        })
        .collect()
}

fn build_micro_cache_from_prepared(nodes: &[PreparedNode]) -> MicroCache {
    let mut builder = MicroCacheBuilder::new(LON_IDX, LAT_IDX, DIVISOR);

    for node in nodes {
        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(node.elev);
            w.write_var_bytes(node.node_tags.as_deref());

            for (dx, dy) in [(1i32, 0i32), (0, 1)] {
                let ncol = node.col + dx;
                let nrow = node.row + dy;
                if ncol < GRID_SIDE as i32 && nrow < GRID_SIDE as i32 {
                    let target_lon = BASE_LON + ncol * 1_500;
                    let target_lat = BASE_LAT + nrow * 1_500;
                    let ph = w.write_size_placeholder();
                    w.write_var_i32(target_lon - node.coord.ilon);
                    w.write_var_i32(target_lat - node.coord.ilat);
                    w.write_mode_and_desc(false, Some(&node.way_tags));
                    w.inject_size(ph);
                }
            }
        }
        builder.finish_node(node.coord.pack_id());
    }
    builder.finish()
}

/// Builds a realistic 20x20 MicroCache2 grid with bidirectional-style links and node tags.
/// `churn_percent` modifies node elevations/tags for the last fraction of sorted nodes.
fn build_micro_cache(nodes: &[(u32, RawCoord)], churn_percent: u32, variant: u16) -> MicroCache {
    let prepared = prepare_nodes(nodes, churn_percent, variant);
    build_micro_cache_from_prepared(&prepared)
}

fn bench_micro_cache(c: &mut Criterion) {
    let nodes = sorted_nodes();
    let prepared_nodes = prepare_nodes(&nodes, 0, 0);
    let cache = build_micro_cache_from_prepared(&prepared_nodes);
    let encoded = cache.encode().expect("encode benchmark micro-cache");

    {
        let mut group = c.benchmark_group("micro_cache_build");
        group.throughput(Throughput::Elements(NODE_COUNT as u64));
        group.bench_function("build_400_nodes", |b| {
            b.iter(|| {
                let built = build_micro_cache_from_prepared(black_box(&prepared_nodes));
                black_box(built.len())
            });
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("micro_cache_encode");
        group.throughput(Throughput::Bytes(encoded.len() as u64));
        group.bench_function("encode_400_nodes", |b| {
            b.iter(|| black_box(black_box(&cache).encode().expect("encode").len()));
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("micro_cache_decode");
        group.throughput(Throughput::Bytes(encoded.len() as u64));
        group.bench_function("decode_400_nodes", |b| {
            b.iter(|| {
                let decoded = MicroCache::decode(
                    black_box(&encoded),
                    LON_IDX,
                    LAT_IDX,
                    DIVISOR,
                    None,
                    None,
                )
                .expect("decode");
                black_box(decoded.len())
            });
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("micro_cache_delta");
        group.throughput(Throughput::Elements(NODE_COUNT as u64));
        for (label, churn) in [("5pct", 5u32), ("20pct", 20u32)] {
            let updated = build_micro_cache(&nodes, churn, 1);
            let delta = MicroCache::calc_delta(&cache, &updated).expect("calc delta");
            group.bench_with_input(
                BenchmarkId::new("calc_delta", label),
                &updated,
                |b, updated| {
                    b.iter(|| {
                        let d = MicroCache::calc_delta(black_box(&cache), black_box(updated))
                            .expect("calc delta");
                        black_box(d.len())
                    });
                },
            );
            group.bench_with_input(
                BenchmarkId::new("add_delta", label),
                &delta,
                |b, delta| {
                    b.iter(|| {
                        let restored =
                            MicroCache::add_delta(black_box(&cache), black_box(delta), false)
                                .expect("add delta");
                        black_box(restored.len())
                    });
                },
            );
        }
        group.finish();
    }
}

fn bench_morton(c: &mut Criterion) {
    const COUNT: usize = 4096;
    let builder = MicroCacheBuilder::new(LON_IDX, LAT_IDX, DIVISOR);
    let coords: Vec<RawCoord> = (0..COUNT)
        .map(|i| {
            let col = (i % 64) as i32;
            let row = (i / 64) as i32;
            RawCoord::new(
                LON_IDX * CELL_SIZE + 100 + col * 400,
                LAT_IDX * CELL_SIZE + 100 + row * 400,
            )
        })
        .collect();
    let packed: Vec<u64> = coords.iter().map(|c| c.pack_id()).collect();
    let ids32: Vec<u32> = packed
        .iter()
        .map(|&id| builder.shrink_id(id))
        .collect();
    let lon_base = LON_IDX * CELL_SIZE;
    let lat_base = LAT_IDX * CELL_SIZE;

    let mut group = c.benchmark_group("morton");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("expand_morton", |b| {
        b.iter(|| {
            let mut sum = 0i64;
            for &id in &ids32 {
                let c = expand_morton(black_box(lon_base), black_box(lat_base), black_box(id));
                sum += i64::from(c.ilon) + i64::from(c.ilat);
            }
            black_box(sum)
        });
    });

    group.bench_function("shrink_morton", |b| {
        b.iter(|| {
            let mut sum = 0u64;
            for &id in &packed {
                sum += u64::from(shrink_morton(
                    black_box(lon_base),
                    black_box(lat_base),
                    black_box(id),
                ));
            }
            black_box(sum)
        });
    });

    group.bench_function("raw_coord_pack_id", |b| {
        b.iter(|| {
            let mut sum = 0u64;
            for c in &coords {
                sum = sum.wrapping_add(black_box(*c).pack_id());
            }
            black_box(sum)
        });
    });

    group.bench_function("raw_coord_from_packed_id", |b| {
        b.iter(|| {
            let mut sum = 0i64;
            for &id in &packed {
                let c = RawCoord::from_packed_id(black_box(id));
                sum += i64::from(c.ilon) + i64::from(c.ilat);
            }
            black_box(sum)
        });
    });

    group.finish();
}

fn bench_stat_coder(c: &mut Criterion) {
    const COUNT: usize = 1024;
    let sorted: Vec<u32> = (0..COUNT)
        .map(|i| (i as u32) * 1_000_003)
        .collect();
    let mut sorted_writer = StatBitWriter::with_capacity(4096);
    sorted_writer.encode_sorted_array(&sorted, 0x2000_0000);
    let sorted_bytes = sorted_writer.finish();

    let diffs: Vec<i32> = (0..COUNT)
        .map(|i| {
            let i = i as i32;
            if i % 17 == 0 {
                -i * 3
            } else {
                (i % 31) - 15
            }
        })
        .collect();
    let mut diff_writer = StatBitWriter::with_capacity(4096);
    for &v in &diffs {
        diff_writer.encode_noisy_diff(v, 10);
    }
    let diff_bytes = diff_writer.finish();

    let predictors: Vec<i32> = (0..COUNT)
        .map(|i| 10_000 + (i as i32) * 37)
        .collect();
    let predicted_values: Vec<i32> = predictors
        .iter()
        .enumerate()
        .map(|(i, &p)| p + ((i as i32 % 19) - 9))
        .collect();
    let mut pred_writer = StatBitWriter::with_capacity(4096);
    for (&value, &predictor) in predicted_values.iter().zip(&predictors) {
        pred_writer.encode_predicted_value(value, predictor);
    }
    let pred_bytes = pred_writer.finish();

    let mut group = c.benchmark_group("stat_coder");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("encode_sorted_array", |b| {
        b.iter(|| {
            let mut w = StatBitWriter::with_capacity(4096);
            w.encode_sorted_array(black_box(&sorted), 0x2000_0000);
            black_box(w.finish().len())
        });
    });

    group.bench_function("decode_sorted_array", |b| {
        b.iter(|| {
            let mut r = StatBitReader::new(black_box(&sorted_bytes));
            let mut out = [0u32; COUNT];
            r.decode_sorted_array(&mut out, 29);
            black_box(out[COUNT - 1])
        });
    });

    group.bench_function("encode_noisy_diff", |b| {
        b.iter(|| {
            let mut w = StatBitWriter::with_capacity(4096);
            for &v in &diffs {
                w.encode_noisy_diff(black_box(v), 10);
            }
            black_box(w.finish().len())
        });
    });

    group.bench_function("decode_noisy_diff", |b| {
        b.iter(|| {
            let mut r = StatBitReader::new(black_box(&diff_bytes));
            let mut sum = 0i64;
            for _ in 0..COUNT {
                sum += i64::from(r.decode_noisy_diff(10));
            }
            black_box(sum)
        });
    });

    group.bench_function("encode_predicted_value", |b| {
        b.iter(|| {
            let mut w = StatBitWriter::with_capacity(4096);
            for (&value, &predictor) in predicted_values.iter().zip(&predictors) {
                w.encode_predicted_value(black_box(value), black_box(predictor));
            }
            black_box(w.finish().len())
        });
    });

    group.bench_function("decode_predicted_value", |b| {
        b.iter(|| {
            let mut r = StatBitReader::new(black_box(&pred_bytes));
            let mut sum = 0i64;
            for &predictor in &predictors {
                sum += i64::from(r.decode_predicted_value(black_box(predictor)));
            }
            black_box(sum)
        });
    });

    group.finish();
}

fn encode_noisy_diff_stream(values: &[i32]) -> Vec<u8> {
    let mut enc = NoisyDiffEncoder::new();
    let mut encoded = Vec::new();
    for pass in 1..=3 {
        let mut w = StatBitWriter::with_capacity(4096);
        enc.begin_pass(&mut w);
        for &v in values {
            enc.encode_signed(v, &mut w);
        }
        if pass == 3 {
            encoded = w.finish();
        }
    }
    encoded
}

fn bench_noisy_diff_coder(c: &mut Criterion) {
    const COUNT: usize = 1024;
    let values: Vec<i32> = (0..COUNT)
        .map(|i| {
            let i = i as i32;
            if i % 23 == 0 {
                i * 13
            } else if i % 5 == 0 {
                -(i % 91)
            } else {
                (i % 7) - 3
            }
        })
        .collect();
    let encoded = encode_noisy_diff_stream(&values);

    let mut group = c.benchmark_group("noisy_diff_coder");
    group.throughput(Throughput::Elements(COUNT as u64));

    group.bench_function("encode_3pass", |b| {
        b.iter(|| {
            let out = encode_noisy_diff_stream(black_box(&values));
            black_box(out.len())
        });
    });

    group.bench_function("decode", |b| {
        b.iter(|| {
            let mut r = StatBitReader::new(black_box(&encoded));
            let dec = NoisyDiffDecoder::from_reader(&mut r).expect("decoder header");
            let mut sum = 0i64;
            for _ in 0..COUNT {
                sum += i64::from(dec.decode_signed(&mut r));
            }
            black_box(sum)
        });
    });

    group.finish();
}

fn make_tag_bytes(pairs: &[(u32, u32)]) -> Vec<u8> {
    let mut w = BitWriter::new();
    let mut last = 0u32;
    for &(idx, val) in pairs {
        w.encode_var_bits(idx - last);
        w.encode_var_bits(val);
        last = idx;
    }
    w.encode_var_bits(0);
    w.finish()
}

fn build_tag_corpus() -> Vec<Option<Vec<u8>>> {
    let unique: Vec<Vec<u8>> = (0..64u32)
        .map(|i| {
            let key = 1 + (i % 13);
            let val = 1 + ((i * 7) % 29);
            let pairs = if i % 4 == 0 {
                vec![(key, val), (key + 11, val + 3)]
            } else {
                vec![(key, val)]
            };
            make_tag_bytes(&pairs)
        })
        .collect();
    let mut corpus = Vec::with_capacity(256);
    for i in 0..256usize {
        if i % 17 == 0 {
            corpus.push(None);
        } else {
            let idx = (i * i + i / 3) % unique.len();
            corpus.push(Some(unique[idx].clone()));
        }
    }
    corpus
}

fn encode_tag_corpus(corpus: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut enc = TagValueEncoder::new();
    let mut encoded = Vec::new();
    for pass in 1..=3 {
        let mut w = BitWriter::new();
        enc.begin_pass(&mut w);
        for item in corpus {
            enc.encode_tag_value_set(item.as_deref(), &mut w);
        }
        if pass == 3 {
            encoded = w.finish();
        }
    }
    encoded
}

fn bench_tag_value_coder(c: &mut Criterion) {
    let corpus = build_tag_corpus();
    let encoded = encode_tag_corpus(&corpus);

    {
        let mut group = c.benchmark_group("tag_value_encoder");
        group.throughput(Throughput::Elements(corpus.len() as u64));
        group.bench_function("encode_corpus_256", |b| {
            b.iter(|| {
                let out = encode_tag_corpus(black_box(&corpus));
                black_box(out.len())
            });
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("tag_value_decoder");
        group.throughput(Throughput::Bytes(encoded.len() as u64));
        group.bench_function("decode_corpus_256", |b| {
            b.iter(|| {
                let mut r = BitReader::new(black_box(&encoded));
                let dec = TagValueDecoder::try_from_reader(&mut r, None).unwrap();
                let mut total = 0usize;
                for _ in 0..corpus.len() {
                    if let Some(set) = dec.decode_tag_value_set(&mut r) {
                        total += set.data.len();
                    }
                }
                black_box(total)
            });
        });
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_micro_cache,
    bench_morton,
    bench_stat_coder,
    bench_noisy_diff_coder,
    bench_tag_value_coder
);
criterion_main!(benches);

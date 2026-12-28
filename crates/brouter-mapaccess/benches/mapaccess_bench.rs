//! Benchmarks for `brouter-mapaccess`:
//! - Multi-threaded `FileSegmentSource` tile cache contention & empty-tile fast path
//! - `WaypointMatcherImpl` segment scanning & snapping latency
//! - `rd5_diff` (`write_rd5_container_with_minor`, `diff_rd5`, `apply_rd5_diff`)

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use brouter_codec::{MicroCacheBuilder, WaypointMatcher};
use brouter_mapaccess::rd5_diff::{apply_rd5_diff, diff_rd5, write_rd5_container_with_minor};
use brouter_mapaccess::source::MemorySegmentReader;
use brouter_mapaccess::{
    FileSegmentSource, MatchedWaypoint, NodePairSet, SegmentReader, SegmentSource,
    WaypointMatcherImpl,
};
use brouter_util::{BitWriter, RawCoord};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

fn make_way_tags(seed: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.encode_var_bits(1);
    w.encode_var_bits(2 + (seed % 5));
    w.encode_var_bits(0);
    w.finish()
}

fn build_micro_cache_bytes(lon_idx: i32, lat_idx: i32, elev: i16, seed: u32) -> Vec<u8> {
    let divisor = 32;
    let cell_size = 1_000_000 / divisor;
    let base_lon = lon_idx * cell_size;
    let base_lat = lat_idx * cell_size;
    let mut b = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);

    let n0 = RawCoord::new(base_lon + 200, base_lat + 200);
    let n1 = RawCoord::new(base_lon + 1200, base_lat + 1500);
    let n2 = RawCoord::new(base_lon + 3500, base_lat + 2200);
    let way = make_way_tags(seed);

    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(elev);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(n1.ilon - n0.ilon);
        w.write_var_i32(n1.ilat - n0.ilat);
        w.write_mode_and_desc(false, Some(&way));
        w.inject_size(ph);
    }
    b.finish_node(n0.pack_id());

    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(elev + 4);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(n0.ilon - n1.ilon);
        w.write_var_i32(n0.ilat - n1.ilat);
        w.write_mode_and_desc(true, None);
        w.inject_size(ph);
        let ph2 = w.write_size_placeholder();
        w.write_var_i32(n2.ilon - n1.ilon);
        w.write_var_i32(n2.ilat - n1.ilat);
        w.write_mode_and_desc(false, Some(&way));
        w.inject_size(ph2);
    }
    b.finish_node(n1.pack_id());

    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(elev + 8);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(n1.ilon - n2.ilon);
        w.write_var_i32(n1.ilat - n2.ilat);
        w.write_mode_and_desc(true, None);
        w.inject_size(ph);
    }
    b.finish_node(n2.pack_id());

    b.finish().encode().unwrap()
}

fn bench_tile_cache_contention(c: &mut Criterion) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_mapaccess_bench_{nonce}"));
    let seg_dir = tmp.join("segments");
    std::fs::create_dir_all(&seg_dir).unwrap();

    const POPULATED: usize = 256;
    const PAYLOAD_LEN: usize = 512;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    for (i, slot) in subs.iter_mut().enumerate().take(POPULATED) {
        *slot = Some(vec![
            (i as u8).wrapping_mul(31).wrapping_add(7);
            PAYLOAD_LEN
        ]);
    }
    tiles[0] = Some(subs);
    let rd5 = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &tiles);
    std::fs::write(seg_dir.join("E0_N0.rd5"), &rd5).unwrap();

    let mut group = c.benchmark_group("tile_cache");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));

    for threads in [1usize, 4, 8] {
        // 1. Hot hit spread across 256 tiles (default 64 MiB cache)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            for sub in 0..POPULATED {
                let p = src.read_verified_sub_tile(&osmf, sub).unwrap().unwrap();
                assert_eq!(p.len(), PAYLOAD_LEN);
            }
            group.throughput(Throughput::Elements(threads as u64));
            group.bench_with_input(
                BenchmarkId::new("hot_hit_spread", threads),
                &threads,
                |b, &n_threads| {
                    b.iter_custom(|iters| {
                        let ready = Barrier::new(n_threads + 1);
                        let go = Barrier::new(n_threads + 1);
                        let start = std::thread::scope(|s| {
                            for tid in 0..n_threads {
                                let src = Arc::clone(&src);
                                let osmf = Arc::clone(&osmf);
                                let ready = &ready;
                                let go = &go;
                                s.spawn(move || {
                                    ready.wait();
                                    go.wait();
                                    let offset = tid * 37;
                                    let mut acc = 0usize;
                                    for i in 0..iters {
                                        let sub = ((i as usize) + offset) % POPULATED;
                                        if let Some(p) =
                                            src.read_verified_sub_tile(&osmf, sub).unwrap()
                                        {
                                            acc = acc.wrapping_add(p.len());
                                        }
                                    }
                                    std::hint::black_box(acc);
                                });
                            }
                            ready.wait();
                            let start = Instant::now();
                            go.wait();
                            start
                        });
                        start.elapsed()
                    });
                },
            );
        }

        // 2. Empty sub-tile fast path (sub_idx = 1023 is empty)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            assert!(src.read_verified_sub_tile(&osmf, 1023).unwrap().is_none());
            group.throughput(Throughput::Elements(threads as u64));
            group.bench_with_input(
                BenchmarkId::new("empty_fastpath", threads),
                &threads,
                |b, &n_threads| {
                    b.iter_custom(|iters| {
                        let ready = Barrier::new(n_threads + 1);
                        let go = Barrier::new(n_threads + 1);
                        let start = std::thread::scope(|s| {
                            for tid in 0..n_threads {
                                let src = Arc::clone(&src);
                                let osmf = Arc::clone(&osmf);
                                let ready = &ready;
                                let go = &go;
                                s.spawn(move || {
                                    ready.wait();
                                    go.wait();
                                    let mut count = 0usize;
                                    for i in 0..iters {
                                        let sub =
                                            POPULATED + (((i as usize) + tid) % (1024 - POPULATED));
                                        if src.read_verified_sub_tile(&osmf, sub).unwrap().is_none()
                                        {
                                            count += 1;
                                        }
                                    }
                                    std::hint::black_box(count);
                                });
                            }
                            ready.wait();
                            let start = Instant::now();
                            go.wait();
                            start
                        });
                        start.elapsed()
                    });
                },
            );
        }

        // 3. Miss + eviction churn (small 64 KiB cache < 256 * 576B working set)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir).with_tile_cache_bytes(64 * 1024));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            group.throughput(Throughput::Elements(threads as u64));
            group.bench_with_input(
                BenchmarkId::new("miss_evict", threads),
                &threads,
                |b, &n_threads| {
                    b.iter_custom(|iters| {
                        let ready = Barrier::new(n_threads + 1);
                        let go = Barrier::new(n_threads + 1);
                        let start = std::thread::scope(|s| {
                            for tid in 0..n_threads {
                                let src = Arc::clone(&src);
                                let osmf = Arc::clone(&osmf);
                                let ready = &ready;
                                let go = &go;
                                s.spawn(move || {
                                    ready.wait();
                                    go.wait();
                                    let offset = tid * 19;
                                    let mut acc = 0usize;
                                    for i in 0..iters {
                                        let sub = ((i as usize) + offset) % POPULATED;
                                        if let Some(p) =
                                            src.read_verified_sub_tile(&osmf, sub).unwrap()
                                        {
                                            acc = acc.wrapping_add(p.len());
                                        }
                                    }
                                    std::hint::black_box(acc);
                                });
                            }
                            ready.wait();
                            let start = Instant::now();
                            go.wait();
                            start
                        });
                        start.elapsed()
                    });
                },
            );
        }
    }

    group.finish();
    let _ = std::fs::remove_dir_all(&tmp);
}

fn bench_waypoint_snapping(c: &mut Criterion) {
    // 10 waypoints spread over ~5 km near 8.7E, 50.0N
    let base_waypoints: Vec<MatchedWaypoint> = (0..10)
        .map(|i| {
            MatchedWaypoint::new(
                format!("wp{i}"),
                RawCoord::new(188_700_000 + i * 5_000, 140_000_000 + (i % 3) * 4_000),
            )
        })
        .collect();

    // 4,000 road segments across the surrounding 1/32° tiles (most far from any waypoint)
    let segments: Vec<(i32, i32, i32, i32, i32, i32)> = (0..4_000i32)
        .map(|i| {
            let gx = (i % 80) * 1_200;
            let gy = (i / 80) * 1_200;
            let lon1 = 188_680_000 + gx;
            let lat1 = 139_980_000 + gy;
            let lon_mid = lon1 + 450;
            let lat_mid = lat1 + 300;
            let lon2 = lon1 + 900;
            let lat2 = lat1 + 700;
            (lon1, lat1, lon_mid, lat_mid, lon2, lat2)
        })
        .collect();

    let island_pairs = NodePairSet::new();

    let mut group = c.benchmark_group("waypoint_matcher");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements((segments.len() * 2) as u64));

    group.bench_function("scan_4000_ways_10_waypoints", |b| {
        b.iter(|| {
            let mut wps = base_waypoints.clone();
            let mut matcher = WaypointMatcherImpl::new(&mut wps, 250.0, &island_pairs);
            for &(lon1, lat1, lon_m, lat_m, lon2, lat2) in &segments {
                if matcher.start(lon1, lat1, lon2, lat2, true) {
                    matcher.transfer_node(lon_m, lat_m);
                    matcher.end();
                }
            }
            std::hint::black_box(wps[0].radius)
        });
    });

    group.finish();
}

fn bench_rd5_diff(c: &mut Criterion) {
    // 25 tiles, 40 populated sub-tiles per tile = 1,000 sub-tiles; 5% modified in updated.
    let mut base_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut upd_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);

    let mut cell_num = 0usize;
    for lon_deg in 0..5i32 {
        for lat_deg in 0..5i32 {
            let tile_idx = (lon_deg * 5 + lat_deg) as usize;
            let mut base_subs = vec![None; 1024];
            let mut upd_subs = vec![None; 1024];
            for k in 0..40i32 {
                let sub_idx = (k * 173) % 1024;
                let lat_sub = sub_idx / 32;
                let lon_sub = sub_idx % 32;
                let sub_idx = sub_idx as usize;
                let lon_i = lon_deg * 32 + lon_sub;
                let lat_i = lat_deg * 32 + lat_sub;
                let enc_base = build_micro_cache_bytes(lon_i, lat_i, 400, cell_num as u32);
                if cell_num.is_multiple_of(20) {
                    // modified (3%) / deleted (1%) / added (1%)
                    if cell_num.is_multiple_of(100) {
                        // deleted in updated
                        base_subs[sub_idx] = Some(enc_base);
                    } else if cell_num % 100 == 20 {
                        // added in updated
                        upd_subs[sub_idx] = Some(enc_base);
                    } else {
                        // modified elevation
                        base_subs[sub_idx] = Some(enc_base);
                        upd_subs[sub_idx] =
                            Some(build_micro_cache_bytes(lon_i, lat_i, 444, cell_num as u32));
                    }
                } else {
                    base_subs[sub_idx] = Some(enc_base.clone());
                    upd_subs[sub_idx] = Some(enc_base);
                }
                cell_num += 1;
            }
            base_tiles[tile_idx] = Some(base_subs);
            upd_tiles[tile_idx] = Some(upd_subs);
        }
    }

    let base_bytes = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &base_tiles);
    let upd_bytes = write_rd5_container_with_minor(11, 1, 1_700_000_100, 3, &upd_tiles);

    let base_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("base.rd5", base_bytes.clone()));
    let upd_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("upd.rd5", upd_bytes));
    let delta_bytes = diff_rd5(Arc::clone(&base_reader), Arc::clone(&upd_reader)).unwrap();
    let delta_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("delta.df5", delta_bytes));

    let mut group = c.benchmark_group("rd5_diff");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Bytes(base_bytes.len() as u64));

    group.bench_function("write_container_25_tiles", |b| {
        b.iter(|| {
            let out = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &base_tiles);
            std::hint::black_box(out.len())
        });
    });

    group.bench_function("diff_5pct_changed", |b| {
        b.iter(|| {
            let out = diff_rd5(Arc::clone(&base_reader), Arc::clone(&upd_reader)).unwrap();
            std::hint::black_box(out.len())
        });
    });

    group.bench_function("apply_5pct_delta", |b| {
        b.iter(|| {
            let out = apply_rd5_diff(Arc::clone(&base_reader), Arc::clone(&delta_reader)).unwrap();
            std::hint::black_box(out.len())
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_tile_cache_contention,
    bench_waypoint_snapping,
    bench_rd5_diff
);
criterion_main!(benches);

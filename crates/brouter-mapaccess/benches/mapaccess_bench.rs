//! Benchmarks for `brouter-mapaccess`:
//! - Multi-threaded `FileSegmentSource` tile cache contention & empty-tile fast path
//! - Single-threaded `FileSegmentSource::read_tile` hot/empty paths
//! - `NodesCache::load_tile_for` cold weave and already-woven fast path
//! - `WaypointMatcherImpl` segment scanning & snapping latency (sparse/dense/island-reject)
//! - `rd5_diff` (`write_rd5_container_with_minor`, `diff_rd5`, `apply_rd5_diff`)

use std::collections::HashMap;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use brouter_codec::{MicroCacheBuilder, WaypointMatcher};
use brouter_expressions::{CompiledProfile, LookupMetadata, WayEvaluator};
use brouter_mapaccess::rd5_diff::{apply_rd5_diff, diff_rd5, write_rd5_container_with_minor};
use brouter_mapaccess::source::MemorySegmentReader;
use brouter_mapaccess::{
    FileSegmentSource, MatchedWaypoint, MemorySegmentSource, NodePairSet, NodesCache,
    SegmentReader, SegmentSource, WaypointMatcherImpl,
};
use brouter_util::{BitWriter, RawCoord};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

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
        std::fs::create_dir_all(&path).expect("create benchmark temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_way_tags(seed: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.encode_var_bits(1);
    w.encode_var_bits(2 + (seed % 5));
    w.encode_var_bits(0);
    w.finish()
}

fn build_micro_cache_with_tags(
    lon_idx: i32,
    lat_idx: i32,
    elev: i16,
    way: &[u8],
) -> Vec<u8> {
    let divisor = 32;
    let cell_size = 1_000_000 / divisor;
    let base_lon = lon_idx * cell_size;
    let base_lat = lat_idx * cell_size;
    let mut b = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);

    let n0 = RawCoord::new(base_lon + 200, base_lat + 200);
    let n1 = RawCoord::new(base_lon + 1200, base_lat + 1500);
    let n2 = RawCoord::new(base_lon + 3500, base_lat + 2200);

    {
        let w = b.writer_mut();
        w.write_bool(false);
        w.write_i16(elev);
        w.write_var_bytes(None);
        let ph = w.write_size_placeholder();
        w.write_var_i32(n1.ilon - n0.ilon);
        w.write_var_i32(n1.ilat - n0.ilat);
        w.write_mode_and_desc(false, Some(way));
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
        w.write_mode_and_desc(false, Some(way));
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

fn build_micro_cache_bytes(lon_idx: i32, lat_idx: i32, elev: i16, seed: u32) -> Vec<u8> {
    let way = make_way_tags(seed);
    build_micro_cache_with_tags(lon_idx, lat_idx, elev, &way)
}

fn build_grid_micro_cache_with_tags(
    lon_idx: i32,
    lat_idx: i32,
    side: usize,
    elev: i16,
    way: &[u8],
) -> Vec<u8> {
    let divisor = 32;
    let cell_size = 1_000_000 / divisor;
    let base_lon = lon_idx * cell_size + 200;
    let base_lat = lat_idx * cell_size + 200;
    let step = 1_200i32;

    let mut coords = Vec::with_capacity(side * side);
    for r in 0..side {
        for c in 0..side {
            coords.push(RawCoord::new(
                base_lon + c as i32 * step,
                base_lat + r as i32 * step,
            ));
        }
    }

    let mut b = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (b.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_unstable_by_key(|&(id, _)| id);

    for &(_, orig) in &order {
        let r = orig / side;
        let c = orig % side;
        let coord = coords[orig];
        {
            let w = b.writer_mut();
            w.write_bool(false);
            w.write_i16(elev + ((r + c) % 17) as i16);
            w.write_var_bytes(None);
            if c + 1 < side {
                let tc = coords[orig + 1];
                let ph = w.write_size_placeholder();
                w.write_var_i32(tc.ilon - coord.ilon);
                w.write_var_i32(tc.ilat - coord.ilat);
                w.write_mode_and_desc(false, Some(way));
                w.inject_size(ph);
            }
            if c > 0 {
                let tc = coords[orig - 1];
                let ph = w.write_size_placeholder();
                w.write_var_i32(tc.ilon - coord.ilon);
                w.write_var_i32(tc.ilat - coord.ilat);
                w.write_mode_and_desc(true, None);
                w.inject_size(ph);
            }
            if r + 1 < side {
                let tc = coords[orig + side];
                let ph = w.write_size_placeholder();
                w.write_var_i32(tc.ilon - coord.ilon);
                w.write_var_i32(tc.ilat - coord.ilat);
                w.write_mode_and_desc(false, Some(way));
                w.inject_size(ph);
            }
            if r > 0 {
                let tc = coords[orig - side];
                let ph = w.write_size_placeholder();
                w.write_var_i32(tc.ilon - coord.ilon);
                w.write_var_i32(tc.ilat - coord.ilat);
                w.write_mode_and_desc(true, None);
                w.inject_size(ph);
            }
        }
        b.finish_node(coord.pack_id());
    }

    b.finish().encode().unwrap()
}

struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::abort();
        }
    }
}

fn bench_contended_reads<M: criterion::measurement::Measurement<Value = Duration>>(
    group: &mut criterion::BenchmarkGroup<'_, M>,
    bench_name: &str,
    n_threads: usize,
    work: impl Fn(usize, u64) + Sync,
) {
    let ready = Barrier::new(n_threads + 1);
    let go = Barrier::new(n_threads + 1);
    let done = Barrier::new(n_threads + 1);
    let current_iters = AtomicU64::new(0);
    let stop = AtomicBool::new(false);

    std::thread::scope(|s| {
        let _panic_guard = AbortOnPanic;
        for tid in 0..n_threads {
            let ready = &ready;
            let go = &go;
            let done = &done;
            let current_iters = &current_iters;
            let stop = &stop;
            let work = &work;
            s.spawn(move || {
                let _panic_guard = AbortOnPanic;
                loop {
                    ready.wait();
                    go.wait();
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let iters = current_iters.load(Ordering::Acquire);
                    work(tid, iters);
                    done.wait();
                }
            });
        }

        group.bench_with_input(
            BenchmarkId::new(bench_name, n_threads),
            &n_threads,
            |b, _| {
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
            },
        );

        ready.wait();
        stop.store(true, Ordering::Release);
        go.wait();
    });
}

fn bench_tile_cache_contention(c: &mut Criterion) {
    let tmp = TempDir::new("brouter_mapaccess_bench");
    let seg_dir = tmp.path().join("segments");
    std::fs::create_dir_all(&seg_dir).unwrap();

    const POPULATED: usize = 256;
    const NODES: usize = 3;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    for (i, slot) in subs.iter_mut().enumerate().take(POPULATED) {
        let (col, row) = (i as i32 % 32, i as i32 / 32);
        *slot = Some(build_micro_cache_bytes(180 * 32 + col, 90 * 32 + row, 100, i as u32));
    }
    tiles[0] = Some(subs);
    let rd5 = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &tiles);
    std::fs::write(seg_dir.join("E0_N0.rd5"), &rd5).unwrap();

    let mut group = c.benchmark_group("tile_cache");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));

    for threads in [1usize, 4, 8] {
        // 1. Hot hit spread across 256 tiles (default cache size)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            for sub in 0..POPULATED {
                let p = src.read_tile(&osmf, sub).unwrap().unwrap();
                assert_eq!(p.node_count(), NODES);
            }
            group.throughput(Throughput::Elements(threads as u64));
            bench_contended_reads(&mut group, "hot_hit_spread", threads, |tid, iters| {
                let offset = tid * 37;
                let mut acc = 0usize;
                for i in 0..iters {
                    let sub = ((i as usize) + offset) % POPULATED;
                    if let Some(p) = src.read_tile(&osmf, sub).unwrap() {
                        acc = acc.wrapping_add(p.node_count());
                    }
                }
                black_box(acc);
            });
        }

        // 2. Empty sub-tile fast path (sub_idx = 1023 is empty)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            assert!(src.read_tile(&osmf, 1023).unwrap().is_none());
            group.throughput(Throughput::Elements(threads as u64));
            bench_contended_reads(&mut group, "empty_fastpath", threads, |tid, iters| {
                let mut count = 0usize;
                for i in 0..iters {
                    let sub = POPULATED + (((i as usize) + tid) % (1024 - POPULATED));
                    if src.read_tile(&osmf, sub).unwrap().is_none() {
                        count += 1;
                    }
                }
                black_box(count);
            });
        }

        // 3. Miss + eviction churn (32 KiB cache smaller than the 256 tiles)
        {
            let src = Arc::new(FileSegmentSource::new(&seg_dir).with_tile_cache_bytes(32 * 1024));
            let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
            group.throughput(Throughput::Elements(threads as u64));
            bench_contended_reads(&mut group, "miss_evict", threads, |tid, iters| {
                let offset = tid * 19;
                let mut acc = 0usize;
                for i in 0..iters {
                    let sub = ((i as usize) + offset) % POPULATED;
                    if let Some(p) = src.read_tile(&osmf, sub).unwrap() {
                        acc = acc.wrapping_add(p.node_count());
                    }
                }
                black_box(acc);
            });
        }
    }

    group.finish();

    // Single-thread hot hit and empty fast path for FileSegmentSource::read_tile
    {
        let src = FileSegmentSource::new(&seg_dir);
        let osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
        let warm = src.read_tile(&osmf, 0).unwrap().unwrap();
        assert_eq!(warm.node_count(), NODES);
        assert!(src.read_tile(&osmf, 1023).unwrap().is_none());

        let mut group = c.benchmark_group("file_segment_verified_sub_tile");
        group.throughput(Throughput::Elements(1));
        group.bench_function("hit_single", |b| {
            b.iter(|| {
                let payload = src
                    .read_tile(black_box(&osmf), black_box(17))
                    .expect("read sub tile")
                    .expect("non-empty tile");
                black_box(payload.node_count())
            });
        });
        group.throughput(Throughput::Elements(1));
        group.bench_function("empty_fastpath_single", |b| {
            b.iter(|| {
                let payload = src
                    .read_tile(black_box(&osmf), black_box(1023))
                    .expect("read empty sub tile");
                black_box(payload.is_none())
            });
        });
        group.throughput(Throughput::Elements(1));
        group.bench_function("open_osm_file_cached_hit", |b| {
            b.iter(|| {
                let file = src
                    .open_osm_file(black_box(180), black_box(90), None)
                    .expect("open osm file")
                    .expect("osm file present");
                black_box(file.instance_id())
            });
        });
        group.finish();
    }
}

type Segment6 = (i32, i32, i32, i32, i32, i32);

fn bench_waypoint_snapping(c: &mut Criterion) {
    // 10 waypoints near 8.7E, 50.0N spread across ~0.005 degrees (~350 m).
    let base_waypoints: Vec<MatchedWaypoint> = (0..10)
        .map(|i| {
            MatchedWaypoint::new(
                format!("wp{i}"),
                RawCoord::new(188_700_000 + i * 5_000, 140_000_000 + (i % 3) * 4_000),
            )
        })
        .collect();

    // 50 waypoints spread across the sparse segment grid to exercise 1D sweep-and-prune.
    let spread_50_waypoints: Vec<MatchedWaypoint> = (0..50)
        .map(|i| {
            MatchedWaypoint::new(
                format!("swp{i}"),
                RawCoord::new(188_682_000 + i * 1_800, 139_982_000 + (i % 5) * 10_000),
            )
        })
        .collect();

    // 512 waypoints spread across the sparse segment grid to guard against sort regressions.
    let spread_512_waypoints: Vec<MatchedWaypoint> = (0..512)
        .map(|i| {
            MatchedWaypoint::new(
                format!("hwp{i}"),
                RawCoord::new(
                    188_680_500 + (i * 185) % 94_000,
                    139_980_500 + ((i * 73) % 58_000),
                ),
            )
        })
        .collect();

    // 4,000 sparse road segments across the surrounding 1/32° tiles (most far from any waypoint).
    let sparse_segments: Vec<Segment6> = (0..4_000i32)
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

    // 4,000 dense segments clustered within the 250 m snap radius of the 10 waypoints.
    let dense_segments: Vec<Segment6> = (0..4_000i32)
        .map(|i| {
            let wp = base_waypoints[(i % 10) as usize].waypoint;
            let dx = ((i * 37) % 1_600) - 800;
            let dy = ((i * 53) % 1_600) - 800;
            let lon1 = wp.ilon + dx;
            let lat1 = wp.ilat + dy;
            let lon2 = lon1 + 400;
            let lat2 = lat1 + 300;
            (lon1, lat1, lon1 + 200, lat1 + 150, lon2, lat2)
        })
        .collect();

    // Island-reject case: every segment is registered as a forbidden island pair, so `start()`
    // rejects it before any geometry work.
    let mut island_pairs = NodePairSet::new();
    for &(lon1, lat1, _, _, lon2, lat2) in &sparse_segments {
        island_pairs.add_temp_pair(
            RawCoord::new(lon1, lat1).pack_id(),
            RawCoord::new(lon2, lat2).pack_id(),
        );
    }
    island_pairs.freeze_temp_pairs();

    let mut group = c.benchmark_group("waypoint_matcher");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements((sparse_segments.len() * 2) as u64));

    let empty_pairs = NodePairSet::new();
    let cases: [(&str, &[MatchedWaypoint], &[Segment6], &NodePairSet); 5] = [
        ("scan_4000_sparse_10wp", &base_waypoints, &sparse_segments, &empty_pairs),
        ("scan_4000_dense_10wp", &base_waypoints, &dense_segments, &empty_pairs),
        ("scan_4000_island_reject", &base_waypoints, &sparse_segments, &island_pairs),
        ("scan_4000_sparse_50wp", &spread_50_waypoints, &sparse_segments, &empty_pairs),
        ("scan_4000_sparse_512wp", &spread_512_waypoints, &sparse_segments, &empty_pairs),
    ];

    for (name, wp_template, segments, pairs) in cases {
        group.bench_function(name, |b| {
            b.iter_batched_ref(
                || wp_template.to_vec(),
                |wps| {
                    let mut matcher = WaypointMatcherImpl::new(wps, 250.0, pairs);
                    for &(lon1, lat1, lon_m, lat_m, lon2, lat2) in black_box(segments) {
                        if matcher.start(lon1, lat1, lon2, lat2, true) {
                            matcher.transfer_node(lon_m, lat_m);
                            matcher.end();
                        }
                    }
                    black_box((wps[0].radius, wps[0].crosspoint));
                },
                BatchSize::SmallInput,
            );
        });
    }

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

    let base_len = base_bytes.len() as u64;
    let upd_len = upd_bytes.len() as u64;
    let base_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("base.rd5", base_bytes));
    let upd_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("upd.rd5", upd_bytes));
    let delta_bytes = diff_rd5(Arc::clone(&base_reader), Arc::clone(&upd_reader)).unwrap();
    let delta_len = delta_bytes.len() as u64;
    let delta_reader: Arc<dyn SegmentReader> =
        Arc::new(MemorySegmentReader::new("delta.df5", delta_bytes));

    let mut group = c.benchmark_group("rd5_diff");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_secs(2));

    group.throughput(Throughput::Bytes(base_len));
    group.bench_function("write_container_25_tiles", |b| {
        b.iter(|| {
            let out = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &base_tiles);
            std::hint::black_box(out.len())
        });
    });

    group.throughput(Throughput::Bytes(base_len + upd_len));
    group.bench_function("diff_5pct_changed", |b| {
        b.iter(|| {
            let out = diff_rd5(Arc::clone(&base_reader), Arc::clone(&upd_reader)).unwrap();
            std::hint::black_box(out.len())
        });
    });

    group.throughput(Throughput::Bytes(base_len + delta_len));
    group.bench_function("apply_5pct_delta", |b| {
        b.iter(|| {
            let out = apply_rd5_diff(Arc::clone(&base_reader), Arc::clone(&delta_reader)).unwrap();
            std::hint::black_box(out.len())
        });
    });

    group.finish();
}

fn bench_nodes_cache_load_tile(c: &mut Criterion) {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    let lookups = Arc::new(
        LookupMetadata::from_file(root.join("fixtures/profiles2/lookups.dat")).expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            root.join("fixtures/profiles2/trekking.brf"),
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking profile"),
    );

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld);
    let way_tags = lookups.way.encode(&ld).expect("encode way tags");

    let lon_degree = 188i32;
    let lat_degree = 140i32;
    let divisor = 32i32;
    let cell_size = 1_000_000 / divisor;
    let lon_idx = lon_degree * divisor + 24;
    let lat_idx = lat_degree * divisor;
    let sub_idx = 24usize;
    let encoded = build_micro_cache_with_tags(lon_idx, lat_idx, 400, &way_tags);

    let mut subs = vec![None; (divisor * divisor) as usize];
    subs[sub_idx] = Some(encoded.clone());
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let tile_idx = ((lon_degree.rem_euclid(5)) * 5 + lat_degree.rem_euclid(5)) as usize;
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container_with_minor(
        lookups.lookup_version,
        lookups.lookup_minor_version,
        1_700_000_000,
        3,
        &tiles,
    );
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);
    let source: Arc<dyn SegmentSource> = Arc::new(mem);
    let lookup_version = lookups.lookup_version;
    let coord = RawCoord::new(
        lon_idx * cell_size + 400,
        lat_idx * cell_size + 400,
    );

    // Sanity check cold weave succeeds and populates the arena.
    {
        let mut cache = NodesCache::new(Arc::clone(&source), lookup_version, false);
        let mut way_eval = WayEvaluator::new(Arc::clone(&profile));
        let loaded = cache
            .load_tile_for(coord.ilon, coord.ilat, &mut way_eval, None, false)
            .expect("cold tile weave");
        assert!(loaded, "synthetic tile should be woven");
        assert!(cache.arena.node_count() > 0);
    }

    let mut warm_cache = NodesCache::new(Arc::clone(&source), lookup_version, false);
    let mut warm_way_eval = WayEvaluator::new(Arc::clone(&profile));
    assert!(
        warm_cache
            .load_tile_for(coord.ilon, coord.ilat, &mut warm_way_eval, None, false)
            .expect("warm tile weave")
    );

    let encoded_400 = build_grid_micro_cache_with_tags(lon_idx, lat_idx, 20, 400, &way_tags);
    let mut subs_400 = vec![None; (divisor * divisor) as usize];
    subs_400[sub_idx] = Some(encoded_400.clone());
    let mut tiles_400: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    tiles_400[tile_idx] = Some(subs_400);
    let rd5_bytes_400 = write_rd5_container_with_minor(
        lookups.lookup_version,
        lookups.lookup_minor_version,
        1_700_000_000,
        3,
        &tiles_400,
    );
    let mut mem_400 = MemorySegmentSource::new();
    mem_400.insert("E5_N50.rd5", rd5_bytes_400);
    let source_400: Arc<dyn SegmentSource> = Arc::new(mem_400);
    {
        let mut cache = NodesCache::new(Arc::clone(&source_400), lookup_version, false);
        let mut way_eval = WayEvaluator::new(Arc::clone(&profile));
        let loaded = cache
            .load_tile_for(coord.ilon, coord.ilat, &mut way_eval, None, false)
            .expect("cold 400-node tile weave");
        assert!(loaded, "synthetic 400-node tile should be woven");
        assert!(cache.arena.node_count() >= 400);
    }

    let mut group = c.benchmark_group("nodes_cache_load_tile");
    group.throughput(Throughput::Bytes(encoded.len() as u64));
    group.bench_function("cold_weave_3node_tile", |b| {
        b.iter_batched(
            || {
                (
                    NodesCache::new(Arc::clone(&source), lookup_version, false),
                    WayEvaluator::new(Arc::clone(&profile)),
                )
            },
            |(mut cache, mut way_eval)| {
                let loaded = cache
                    .load_tile_for(
                        black_box(coord.ilon),
                        black_box(coord.ilat),
                        &mut way_eval,
                        None,
                        false,
                    )
                    .expect("cold tile weave");
                black_box((loaded, cache.arena.node_count(), cache.arena.link_count()))
            },
            BatchSize::SmallInput,
        );
    });
    group.throughput(Throughput::Bytes(encoded_400.len() as u64));
    group.bench_function("cold_weave_400node_tile", |b| {
        b.iter_batched(
            || {
                (
                    NodesCache::new(Arc::clone(&source_400), lookup_version, false),
                    WayEvaluator::new(Arc::clone(&profile)),
                )
            },
            |(mut cache, mut way_eval)| {
                let loaded = cache
                    .load_tile_for(
                        black_box(coord.ilon),
                        black_box(coord.ilat),
                        &mut way_eval,
                        None,
                        false,
                    )
                    .expect("cold 400-node tile weave");
                black_box((loaded, cache.arena.node_count(), cache.arena.link_count()))
            },
            BatchSize::SmallInput,
        );
    });
    group.throughput(Throughput::Elements(1));
    group.bench_function("woven_fastpath", |b| {
        b.iter(|| {
            let loaded = warm_cache
                .load_tile_for(
                    black_box(coord.ilon),
                    black_box(coord.ilat),
                    &mut warm_way_eval,
                    None,
                    false,
                )
                .expect("woven tile fast path");
            black_box((loaded, warm_cache.arena.node_count()))
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_tile_cache_contention,
    bench_waypoint_snapping,
    bench_rd5_diff,
    bench_nodes_cache_load_tile
);
criterion_main!(benches);

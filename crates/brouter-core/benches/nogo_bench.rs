//! Reproducible micro- and end-to-end benchmarks for nogo checking.
//!
//! Run with: `cargo bench -p brouter-core --bench nogo_bench`
//! Optional filter: `cargo bench -p brouter-core --bench nogo_bench -- circles`

use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brouter_codec::MicroCacheBuilder;
use brouter_core::config::{RoutingConfig, SearchContext};
use brouter_core::{NogoArea, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{MemorySegmentSource, rd5_diff::write_rd5_container};
use brouter_util::RawCoord;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (i64::from(hi) - i64::from(lo) + 1) as u64;
        (i64::from(lo) + (self.next_u64() % span) as i64) as i32
    }

    fn unit_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + self.unit_f64() * (hi - lo)
    }
}

const BASE_LON: i32 = 188_500_000;
const BASE_LAT: i32 = 140_000_000;

fn make_circles(
    rng: &mut Rng,
    count: usize,
    spread: i32,
    r_min: f64,
    r_max: f64,
    soft: bool,
) -> Vec<NogoArea> {
    (0..count)
        .map(|i| {
            let cx = BASE_LON + rng.range_i32(-spread, spread);
            let cy = BASE_LAT + rng.range_i32(-spread, spread);
            let r = rng.range_f64(r_min, r_max);
            let w = if soft {
                Some(rng.range_f64(1.0, 10.0))
            } else {
                None
            };
            NogoArea::circle(format!("c{i}"), RawCoord::new(cx, cy), r, w)
        })
        .collect()
}

fn make_star_polygon(
    rng: &mut Rng,
    name: String,
    cx: i32,
    cy: i32,
    verts: usize,
    r_outer: f64,
    weight: Option<f64>,
) -> NogoArea {
    let mut pts = Vec::with_capacity(verts);
    let phase = rng.range_f64(0.0, std::f64::consts::TAU);
    for k in 0..verts {
        let ang = phase + (k as f64) * std::f64::consts::TAU / (verts as f64);
        let rad = if k % 2 == 0 { r_outer } else { r_outer * 0.45 };
        let dx = (rad * ang.cos()).round() as i32;
        let dy = (rad * ang.sin()).round() as i32;
        pts.push(RawCoord::new(cx + dx, cy + dy));
    }
    NogoArea::polygon(name, pts, true, weight)
}

fn make_polygons(
    rng: &mut Rng,
    count: usize,
    verts: usize,
    spread: i32,
    r_min_units: f64,
    r_max_units: f64,
    soft: bool,
) -> Vec<NogoArea> {
    (0..count)
        .map(|i| {
            let cx = BASE_LON + rng.range_i32(-spread, spread);
            let cy = BASE_LAT + rng.range_i32(-spread, spread);
            let r = rng.range_f64(r_min_units, r_max_units);
            let w = if soft {
                Some(rng.range_f64(1.0, 10.0))
            } else {
                None
            };
            make_star_polygon(rng, format!("p{i}"), cx, cy, verts, r, w)
        })
        .collect()
}

fn make_polylines(rng: &mut Rng, count: usize, verts: usize, spread: i32) -> Vec<NogoArea> {
    (0..count)
        .map(|i| {
            let mut x = BASE_LON + rng.range_i32(-spread, spread);
            let mut y = BASE_LAT + rng.range_i32(-spread, spread);
            let mut pts = Vec::with_capacity(verts);
            for _ in 0..verts {
                pts.push(RawCoord::new(x, y));
                x += rng.range_i32(-1_500, 1_500);
                y += rng.range_i32(-1_500, 1_500);
            }
            let w = if i % 2 == 0 {
                Some(rng.range_f64(5.0, 50.0))
            } else {
                None
            };
            NogoArea::polygon(format!("l{i}"), pts, false, w)
        })
        .collect()
}

fn make_segments(
    rng: &mut Rng,
    count: usize,
    spread: i32,
    len_min: i32,
    len_max: i32,
) -> Vec<(i32, i32, i32, i32)> {
    (0..count)
        .map(|_| {
            let x1 = BASE_LON + rng.range_i32(-spread, spread);
            let y1 = BASE_LAT + rng.range_i32(-spread, spread);
            let ang = rng.range_f64(0.0, std::f64::consts::TAU);
            let len = rng.range_i32(len_min, len_max) as f64;
            let x2 = x1 + (len * ang.cos()).round() as i32;
            let y2 = y1 + (len * ang.sin()).round() as i32;
            (x1, y1, x2, y2)
        })
        .collect()
}

fn make_polygon_crossing_segments(
    rng: &mut Rng,
    polys: &[NogoArea],
    count: usize,
) -> Vec<(i32, i32, i32, i32)> {
    (0..count)
        .map(|i| {
            let p = &polys[i % polys.len()];
            let c = p.center;
            let span = 7_500;
            let x1 = c.ilon + rng.range_i32(-span, span);
            let y1 = c.ilat + rng.range_i32(-span, span);
            let x2 = c.ilon + rng.range_i32(-span, span);
            let y2 = c.ilat + rng.range_i32(-span, span);
            (x1, y1, x2, y2)
        })
        .collect()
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

fn make_ctx(profile: &Arc<CompiledProfile>, nogos: Vec<NogoArea>) -> SearchContext {
    let req = RoutingRequest::new(vec![]);
    let cfg = RoutingConfig::from_profile(profile, &req);
    SearchContext::new(Arc::clone(profile), cfg, nogos, None)
}

fn selected(filter: Option<&str>, name: &str) -> bool {
    filter.is_none_or(|pat| name.contains(pat))
}

fn percentile(times: &[Duration], p: f64) -> Duration {
    let idx = ((times.len().saturating_sub(1) as f64) * p).round() as usize;
    times[idx.min(times.len().saturating_sub(1))]
}

fn ensure_profile(
    slot: &mut Option<(Arc<LookupMetadata>, Arc<CompiledProfile>)>,
) -> &(Arc<LookupMetadata>, Arc<CompiledProfile>) {
    slot.get_or_insert_with(load_profile)
}

fn run_timed<R>(
    name: &str,
    ops: usize,
    iters: usize,
    mut f: impl FnMut() -> R,
    format_check: impl Fn(&R) -> String,
) {
    // Warmup
    let warm = black_box(f());
    let mut times: Vec<Duration> = Vec::with_capacity(iters);
    let mut last = warm;
    for _ in 0..iters {
        let t0 = Instant::now();
        last = black_box(f());
        times.push(t0.elapsed());
    }
    times.sort_unstable();
    let med = percentile(&times, 0.5);
    let p25 = percentile(&times, 0.25);
    let p75 = percentile(&times, 0.75);
    let p95 = percentile(&times, 0.95);
    let min = times[0];
    let max = times[times.len() - 1];
    let ns_per_op = med.as_secs_f64() * 1e9 / (ops.max(1) as f64);
    println!(
        "{name:<32} | med {:>8.3} ms | IQR {:>8.3}..{:>8.3} ms | p95 {:>8.3} ms | min..max {:>6.3}..{:>6.3} ms | {:>8.1} ns/op | {}",
        med.as_secs_f64() * 1e3,
        p25.as_secs_f64() * 1e3,
        p75.as_secs_f64() * 1e3,
        p95.as_secs_f64() * 1e3,
        min.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3,
        ns_per_op,
        format_check(&last),
    );
}

fn eval_segments(ctx: &mut SearchContext, segs: &[(i32, i32, i32, i32)]) -> (f64, u64) {
    let mut sum_cost = 0.0f64;
    let mut hard_hits = 0u64;
    for &(x1, y1, x2, y2) in segs {
        let ev = ctx.calc_distance(x1, y1, x2, y2, 0.0);
        if ev.nogo_cost < 0.0 {
            hard_hits += 1;
        } else {
            sum_cost += ev.nogo_cost;
        }
    }
    (sum_cost, hard_hits)
}

type SyntheticEdge<'a> = (usize, usize, &'a [u8], &'a [(RawCoord, i16)]);

fn build_grid_rd5(
    lookups: &LookupMetadata,
    n: usize,
) -> (MemorySegmentSource, Vec<RawCoord>) {
    let divisor = 32;
    let lon_deg = 188;
    let lat_deg = 140;
    let lon_idx = lon_deg * divisor + 23;
    let lat_idx = lat_deg * divisor;
    let cell = 1_000_000 / divisor; // 31_250
    let origin_lon = lon_idx * cell + 2_000;
    let origin_lat = lat_idx * cell + 2_000;
    let step = 1_200;

    let mut coords = Vec::with_capacity(n * n);
    let mut elevs = Vec::with_capacity(n * n);
    for r in 0..n {
        for c in 0..n {
            coords.push(RawCoord::new(
                origin_lon + c as i32 * step,
                origin_lat + r as i32 * step,
            ));
            elevs.push(400);
        }
    }

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld);
    let way_tags = lookups.way.encode(&ld).expect("encode way tags");
    let mut edges: Vec<SyntheticEdge<'_>> = Vec::with_capacity(2 * n * (n - 1));
    for r in 0..n {
        for c in 0..n {
            let u = r * n + c;
            if c + 1 < n {
                edges.push((u, u + 1, &way_tags, &[]));
            }
            if r + 1 < n {
                edges.push((u, u + n, &way_tags, &[]));
            }
        }
    }

    let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_by_key(|&(id, _)| id);

    for &(_, orig) in &order {
        let c = coords[orig];
        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(elevs[orig]);
            w.write_var_bytes(None);
            for &(u, v, tags, _) in &edges {
                if u == orig {
                    let tc = coords[v];
                    let ph = w.write_size_placeholder();
                    w.write_var_i32(tc.ilon - c.ilon);
                    w.write_var_i32(tc.ilat - c.ilat);
                    w.write_mode_and_desc(false, Some(tags));
                    w.inject_size(ph);
                } else if v == orig {
                    let tc = coords[u];
                    let ph = w.write_size_placeholder();
                    w.write_var_i32(tc.ilon - c.ilon);
                    w.write_var_i32(tc.ilat - c.ilat);
                    w.write_mode_and_desc(true, Some(tags));
                    w.inject_size(ph);
                }
            }
        }
        builder.finish_node(c.pack_id());
    }

    let encoded = builder.finish().encode().expect("encode microcache");
    let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
    let sub_idx = 23usize;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[sub_idx] = Some(encoded);
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);
    (mem, coords)
}

fn main() {
    let filter = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    let filter_ref = filter.as_deref();
    let mut loaded_profile: Option<(Arc<LookupMetadata>, Arc<CompiledProfile>)> = None;

    println!("=== brouter-core nogo benchmarks ===");
    println!(
        "Columns: median, IQR (p25..p75), p95, min..max, throughput; times in milliseconds unless noted"
    );

    // 1. Circle workloads (10, 50, 200)
    for &n in &[10usize, 50, 200] {
        let name = format!("circles_{n}_hard_miss");
        if selected(filter_ref, &name) {
            let mut rng = Rng::new(0x1000 + n as u64);
            let nogos = make_circles(&mut rng, n, 120_000, 50.0, 300.0, false);
            let segs = make_segments(&mut rng, 10_000, 120_000, 200, 2_500);
            let (_, profile) = ensure_profile(&mut loaded_profile);
            let mut ctx = make_ctx(profile, nogos);
            run_timed(
                &name,
                segs.len(),
                21,
                || eval_segments(&mut ctx, &segs),
                |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
            );
        }

        let name2 = format!("circles_{n}_soft_mixed");
        if selected(filter_ref, &name2) {
            let mut rng2 = Rng::new(0x2000 + n as u64);
            let nogos2 = make_circles(&mut rng2, n, 25_000, 150.0, 600.0, true);
            let segs2 = make_segments(&mut rng2, 10_000, 25_000, 500, 5_000);
            let (_, profile) = ensure_profile(&mut loaded_profile);
            let mut ctx2 = make_ctx(profile, nogos2);
            run_timed(
                &name2,
                segs2.len(),
                21,
                || eval_segments(&mut ctx2, &segs2),
                |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
            );
        }
    }

    // 2. Complex concave polygon workloads (10, 50; 32 verts & 64 verts)
    for &n in &[10usize, 50] {
        let miss_name = format!("poly_{n}_v32_soft_miss");
        let hit_name = format!("poly_{n}_v32_soft_hit");
        let hard_name = format!("poly_{n}_v64_hard_mixed");
        let need_v32 = selected(filter_ref, &miss_name) || selected(filter_ref, &hit_name);
        let need_v64 = selected(filter_ref, &hard_name);
        if !need_v32 && !need_v64 {
            continue;
        }

        if need_v32 {
            let mut rng = Rng::new(0x3000 + n as u64);
            let nogos = make_polygons(&mut rng, n, 32, 120_000, 2_000.0, 7_000.0, true);
            let segs_miss = make_segments(&mut rng, 10_000, 120_000, 200, 2_500);
            let segs_hit = make_polygon_crossing_segments(&mut rng, &nogos, 5_000);
            let (_, profile) = ensure_profile(&mut loaded_profile);
            let mut ctx = make_ctx(profile, nogos);

            if selected(filter_ref, &miss_name) {
                run_timed(
                    &miss_name,
                    segs_miss.len(),
                    21,
                    || eval_segments(&mut ctx, &segs_miss),
                    |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
                );
            }
            if selected(filter_ref, &hit_name) {
                run_timed(
                    &hit_name,
                    segs_hit.len(),
                    21,
                    || eval_segments(&mut ctx, &segs_hit),
                    |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
                );
            }
        }

        if need_v64 {
            let mut rng2 = Rng::new(0x4000 + n as u64);
            let nogos_h = make_polygons(&mut rng2, n, 64, 30_000, 2_000.0, 6_000.0, false);
            let segs_h = make_segments(&mut rng2, 10_000, 30_000, 400, 4_000);
            let (_, profile) = ensure_profile(&mut loaded_profile);
            let mut ctx_h = make_ctx(profile, nogos_h);
            run_timed(
                &hard_name,
                segs_h.len(),
                21,
                || eval_segments(&mut ctx_h, &segs_h),
                |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
            );
        }
    }

    // 3. Mixed workload: 100 circles + 20 soft 32-vert polys + 10 polylines
    for (label, spread) in [("mixed_130_miss", 120_000), ("mixed_130_dense", 25_000)] {
        if !selected(filter_ref, label) {
            continue;
        }
        let mut rng = Rng::new(0x5000 + spread as u64);
        let mut nogos = make_circles(&mut rng, 50, spread, 80.0, 350.0, false);
        nogos.extend(make_circles(&mut rng, 50, spread, 80.0, 350.0, true));
        nogos.extend(make_polygons(&mut rng, 20, 32, spread, 2_000.0, 6_000.0, true));
        nogos.extend(make_polylines(&mut rng, 10, 16, spread));
        let segs = make_segments(&mut rng, 10_000, spread, 200, 3_000);
        let (_, profile) = ensure_profile(&mut loaded_profile);
        let mut ctx = make_ctx(profile, nogos);
        run_timed(
            label,
            segs.len(),
            21,
            || eval_segments(&mut ctx, &segs),
            |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
        );
    }

    // 4. Lifecycle: clean_nogo_list + probes + restore_nogo_list over 100 legs
    if selected(filter_ref, "lifecycle_100nogos_100legs") {
        let mut rng = Rng::new(0x6000);
        let mut nogos = make_circles(&mut rng, 50, 50_000, 100.0, 400.0, false);
        nogos.extend(make_polygons(&mut rng, 50, 32, 50_000, 2_000.0, 6_000.0, true));
        let wps: Vec<[RawCoord; 2]> = (0..100)
            .map(|i| {
                let a = if i % 5 == 0 {
                    nogos[i % nogos.len()].center
                } else {
                    RawCoord::new(
                        BASE_LON + rng.range_i32(-50_000, 50_000),
                        BASE_LAT + rng.range_i32(-50_000, 50_000),
                    )
                };
                let b = RawCoord::new(
                    BASE_LON + rng.range_i32(-50_000, 50_000),
                    BASE_LAT + rng.range_i32(-50_000, 50_000),
                );
                [a, b]
            })
            .collect();
        let probes = make_segments(&mut rng, 50, 50_000, 200, 2_000);
        let (_, profile) = ensure_profile(&mut loaded_profile);
        let mut ctx = make_ctx(profile, nogos);
        run_timed(
            "lifecycle_100nogos_100legs",
            wps.len(),
            15,
            || {
                let mut total = 0.0;
                let mut hard = 0u64;
                for pair in &wps {
                    ctx.clean_nogo_list(pair);
                    let (s, h) = eval_segments(&mut ctx, &probes);
                    total += s;
                    hard += h;
                    ctx.restore_nogo_list();
                }
                (total, hard)
            },
            |&(sum, hard)| format!("hard={hard} sum={sum:.2}"),
        );
    }

    // 5. End-to-end RoutingEngine::route on a synthetic 20x20 grid RD5
    const E2E_LABELS: [&str; 4] = [
        "e2e_route_20x20_0nogos",
        "e2e_route_20x20_100circles",
        "e2e_route_20x20_50soft_polys",
        "e2e_route_20x20_mixed_120",
    ];
    if E2E_LABELS.iter().any(|label| selected(filter_ref, label)) {
        let (lookups, profile) = ensure_profile(&mut loaded_profile);
        let (mem, coords) = build_grid_rd5(lookups, 20);
        let engine = RoutingEngine::new(Arc::new(mem), Arc::clone(profile));
        let start = coords[0];
        let end = coords[coords.len() - 1];
        let min_lon = start.ilon + 3_000;
        let max_lon = end.ilon - 3_000;
        let min_lat = start.ilat + 3_000;
        let max_lat = end.ilat - 3_000;

        let mut rng_c = Rng::new(0x7001);
        let e2e_circles: Vec<NogoArea> = (0..100)
            .map(|i| {
                let cx = rng_c.range_i32(min_lon, max_lon);
                let cy = rng_c.range_i32(min_lat, max_lat);
                let w = if i < 20 { None } else { Some(rng_c.range_f64(1.0, 5.0)) };
                NogoArea::circle(format!("ec{i}"), RawCoord::new(cx, cy), 45.0, w)
            })
            .collect();

        let mut rng_p = Rng::new(0x7002);
        let e2e_polys: Vec<NogoArea> = (0..50)
            .map(|i| {
                let cx = rng_p.range_i32(min_lon, max_lon);
                let cy = rng_p.range_i32(min_lat, max_lat);
                let w = Some(rng_p.range_f64(1.0, 4.0));
                make_star_polygon(
                    &mut rng_p,
                    format!("ep{i}"),
                    cx,
                    cy,
                    32,
                    900.0,
                    w,
                )
            })
            .collect();

        let mut e2e_mixed = e2e_circles.clone();
        e2e_mixed.extend(e2e_polys.iter().take(20).cloned());

        for (label, nogos) in [
            ("e2e_route_20x20_0nogos", Vec::new()),
            ("e2e_route_20x20_100circles", e2e_circles),
            ("e2e_route_20x20_50soft_polys", e2e_polys),
            ("e2e_route_20x20_mixed_120", e2e_mixed),
        ] {
            if !selected(filter_ref, label) {
                continue;
            }
            let mut req = RoutingRequest::new(vec![
                WaypointInput::from_coord("from", start),
                WaypointInput::from_coord("to", end),
            ]);
            req.nogos = nogos;
            // Routing-only e2e timing: skip GPX/GeoJSON serialization overhead.
            req.skip_format = true;
            run_timed(
                label,
                1,
                11,
                || {
                    let out = engine.route(&req).expect("route succeeds");
                    let t = out.track.expect("track present");
                    (t.cost, t.distance)
                },
                |&(cost, dist)| format!("cost={cost} dist={dist}"),
            );
        }
    }
}

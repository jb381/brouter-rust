//! Mathematical routing invariants, elevation post-check parity, direct beeline cost,
//! no-go commutativity/monotonicity, polygon geometry properties, and compact GraphArena safety.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use brouter_codec::MicroCacheBuilder;
use brouter_core::{
    AltRefCache, MessageData, NogoArea, OsmTrack, OutputFormat, PathElement, RoutingConfig,
    RoutingEngine, RoutingError, RoutingRequest, TurnInstructionMode, WaypointInput,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{
    GraphArena, MemorySegmentSource, NodesCache, OsmFile, PhysicalFile, Result as MapResult,
    SegmentBounds, SegmentReader, SegmentSource, DecodedTile, rd5_diff::write_rd5_container,
};
use brouter_util::{RawCoord, destination};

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
        let span = (i64::from(hi) - i64::from(lo) + 1).max(1) as u64;
        (i64::from(lo) + (self.next_u64() % span) as i64) as i32
    }
}

/// Builds a 3-corridor parallel network (north, mid, south) inside E5_N50 with a bridge
/// (`selev = i16::MIN`) on the middle corridor so we can test both no-go invariants and
/// bridge elevation interpolation.
fn build_three_corridor_rd5(lookups: &LookupMetadata) -> (MemorySegmentSource, [RawCoord; 7]) {
    let divisor = 32;
    let cell = 1_000_000 / divisor;
    let lon_deg = 188;
    let lat_deg = 140;
    let lon_idx = lon_deg * divisor + 23;
    let lat_idx = lat_deg * divisor;
    let base_lon = lon_idx * cell;
    let base_lat = lat_idx * cell;

    let coords = [
        RawCoord::new(base_lon + 500, base_lat + 5000),   // 0: start
        RawCoord::new(base_lon + 2000, base_lat + 5000),  // 1: west hub
        RawCoord::new(base_lon + 6000, base_lat + 6800),  // 2: north (longest)
        RawCoord::new(base_lon + 6000, base_lat + 5000),  // 3: mid (shortest, bridge i16::MIN)
        RawCoord::new(base_lon + 6000, base_lat + 3400),  // 4: south (medium)
        RawCoord::new(base_lon + 10000, base_lat + 5000), // 5: east hub
        RawCoord::new(base_lon + 11500, base_lat + 5000), // 6: end
    ];

    let mut ld_cw = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld_cw);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_cw);
    let cw_tags = lookups.way.encode(&ld_cw).unwrap();

    let mut ld_res = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_res);
    let res_tags = lookups.way.encode(&ld_res).unwrap();

    let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_by_key(|&(id, _)| id);

    // Node 3 is a bridge/underpass with missing elevation (`i16::MIN`).
    let elevs = [400i16, 400, 440, i16::MIN, 420, 480, 480];
    let edges: &[(usize, usize, &[u8])] = &[
        (0, 1, &cw_tags),
        (1, 2, &res_tags),
        (2, 5, &res_tags),
        (1, 3, &cw_tags),
        (3, 5, &cw_tags),
        (1, 4, &cw_tags),
        (4, 5, &cw_tags),
        (5, 6, &cw_tags),
    ];

    for &(_, orig) in &order {
        let c = coords[orig];
        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(elevs[orig]);
            w.write_var_bytes(None);

            for &(u, v, tags) in edges {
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

    let encoded = builder.finish().encode().unwrap();
    let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
    let sub_idx = 23usize; // lat_sub = 0, lon_sub = 23
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[sub_idx] = Some(encoded);
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);
    (mem, coords)
}

#[test]
fn nogo_commutativity_monotonicity_and_bridge_elevation_interpolation() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let engine = RoutingEngine::new(Arc::new(mem), profile);

    // 1. Baseline chooses shortest middle corridor across the i16::MIN bridge node;
    //    `post_elevation_check` must interpolate the missing bridge elevation cleanly!
    let mut base_req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[6]),
    ]);
    base_req.format = OutputFormat::GeoJson;
    let base_out = engine.route(&base_req).expect("base route");
    let base_track = base_out.track.as_ref().expect("track");
    assert!(
        base_track.nodes.iter().all(|n| n.selev != i16::MIN),
        "post_elevation_check must fill missing bridge elevation"
    );
    // Bridge node (coords[3]) should be interpolated strictly between 400 (100m) and 480 (120m)
    let bridge_node = base_track
        .nodes
        .iter()
        .find(|n| n.coord == coords[3])
        .expect("expected baseline to cross middle corridor");
    assert!(
        bridge_node.selev > 400 && bridge_node.selev < 480,
        "expected interpolated bridge selev in (400, 480), got {}",
        bridge_node.selev
    );

    // 2. Determinism across all 4 export formats
    for fmt in [
        OutputFormat::GeoJson,
        OutputFormat::Gpx,
        OutputFormat::Kml,
        OutputFormat::Csv,
    ] {
        let mut r = base_req.clone();
        r.format = fmt;
        let a = engine.route(&r).expect("run A").formatted;
        let b = engine.route(&r).expect("run B").formatted;
        assert_eq!(a, b, "format {fmt:?} must be deterministic");
    }

    // 3. Soft no-go commutativity & monotonicity (overlapping circle + polygon + polyline)
    let soft_circle = NogoArea::circle("c1", coords[3], 120.0, Some(3.5));
    let soft_poly = NogoArea::polygon(
        "p1",
        vec![
            RawCoord::new(coords[3].ilon - 600, coords[3].ilat - 600),
            RawCoord::new(coords[3].ilon + 600, coords[3].ilat - 600),
            RawCoord::new(coords[3].ilon + 600, coords[3].ilat + 600),
            RawCoord::new(coords[3].ilon - 600, coords[3].ilat + 600),
        ],
        true,
        Some(0.0), // weight 0 must NOT erase earlier penalty
    );
    let soft_line = NogoArea::polygon(
        "l1",
        vec![
            RawCoord::new(coords[3].ilon, coords[3].ilat - 800),
            RawCoord::new(coords[3].ilon, coords[3].ilat + 800),
        ],
        false,
        Some(2.0),
    );

    let mut req_abc = base_req.clone();
    req_abc.nogos = vec![soft_circle.clone(), soft_poly.clone(), soft_line.clone()];
    let mut req_cba = base_req.clone();
    req_cba.nogos = vec![soft_line, soft_poly, soft_circle];

    let cost_abc = engine.route(&req_abc).expect("abc").track.unwrap().cost;
    let cost_cba = engine.route(&req_cba).expect("cba").track.unwrap().cost;
    assert_eq!(cost_abc, cost_cba, "overlapping soft no-gos must be order-independent");
    assert!(
        cost_abc >= base_track.cost,
        "adding soft no-gos must never decrease route cost ({cost_abc} < {})",
        base_track.cost
    );

    // 4. Hard no-go monotonicity & exclusion
    let mut req_hard = base_req.clone();
    req_hard.nogos = vec![NogoArea::circle("hard_mid", coords[3], 120.0, None)];
    let hard_track = engine.route(&req_hard).expect("hard").track.unwrap();
    assert!(
        !hard_track.nodes.iter().any(|n| n.coord == coords[3]),
        "hard no-go must exclude blocked middle node"
    );
    assert!(hard_track.cost >= base_track.cost);
}

#[test]
fn direct_beeline_leg_has_zero_cost_and_fills_start_elevation() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let engine = RoutingEngine::new(Arc::new(mem), profile);

    // Leg 0: direct beeline coords[0] -> coords[1], Leg 1: routed coords[1] -> coords[6]
    let mut wp0 = WaypointInput::from_coord("from", coords[0]);
    wp0.is_direct = true;
    let req_with_beeline = RoutingRequest::new(vec![
        wp0,
        WaypointInput::from_coord("via", coords[1]),
        WaypointInput::from_coord("to", coords[6]),
    ]);
    let req_routed_tail = RoutingRequest::new(vec![
        WaypointInput::from_coord("via", coords[1]),
        WaypointInput::from_coord("to", coords[6]),
    ]);

    let full_track = engine.route(&req_with_beeline).expect("beeline").track.unwrap();
    let tail_track = engine.route(&req_routed_tail).expect("tail").track.unwrap();

    // Upstream Java parity: direct beeline leg contributes 0 cost, and leading i16::MIN
    // elevations are filled from the first valid elevation on the routed tail.
    assert_eq!(
        full_track.cost, tail_track.cost,
        "direct beeline leg must contribute 0 cost (matching Java BRouter)"
    );
    assert!(full_track.distance > tail_track.distance);
    assert!(
        full_track.nodes.iter().all(|n| n.selev != i16::MIN),
        "beeline start points must inherit elevation via post_elevation_check"
    );
}

#[test]
fn post_elevation_check_handles_incline_tags_and_endpoints() {
    let mut track = OsmTrack::new("incline");
    let make_elem = |ilon: i32, selev: i16, tags: Option<&str>| {
        let msg = tags.map(|t| MessageData {
            way_key_values: Some(t.into()),
            ele: selev,
            ..Default::default()
        });
        PathElement::new(RawCoord::new(ilon, 140_000_000), selev, 0, msg)
    };
    // Leading i16::MIN, two valid anchor points, bridge gap with incline=5%, exit anchor, two trailing i16::MIN
    track.nodes = vec![
        make_elem(188_000_000, i16::MIN, None),
        make_elem(188_001_000, 400, Some("highway=cycleway")),
        make_elem(188_002_000, 404, Some("highway=cycleway")),
        make_elem(188_003_000, i16::MIN, Some("highway=cycleway incline=5%")),
        make_elem(188_004_000, i16::MIN, Some("highway=cycleway incline=5%")),
        make_elem(188_005_000, 440, Some("highway=cycleway")),
        make_elem(188_006_000, 444, Some("highway=cycleway")),
        make_elem(188_007_000, i16::MIN, None),
        make_elem(188_008_000, i16::MIN, None),
    ];

    track.post_elevation_check();
    assert_eq!(track.nodes[0].selev, 400, "leading missing elev backfilled");
    assert_eq!(track.nodes[7].selev, 444, "first trailing missing elev filled");
    assert_eq!(track.nodes[8].selev, 444, "consecutive trailing missing elev filled");
    assert!(track.nodes[3].selev > 400 && track.nodes[3].selev < 444);
    assert!(track.nodes[4].selev > track.nodes[3].selev);

    // Distinct junction points in append_track must NOT be dropped or have elevations overwritten
    let mut t1 = OsmTrack::new("a");
    t1.nodes = vec![
        make_elem(188_000_000, 400, None),
        make_elem(188_001_000, i16::MIN, None),
    ];
    let mut t2 = OsmTrack::new("b");
    t2.nodes = vec![
        make_elem(188_005_000, 500, None),
        make_elem(188_006_000, 520, None),
    ];
    t1.append_track(t2);
    assert_eq!(t1.nodes.len(), 4, "distinct junction points must be preserved");
    assert_eq!(t1.nodes[1].selev, i16::MIN, "distinct junction must not copy next leg elevation");
    assert_eq!(t1.nodes[2].coord, RawCoord::new(188_005_000, 140_000_000));
}

#[test]
fn polygon_winding_and_intersection_randomized_properties() {
    let mut rng = Rng::new(0x9017_6000);

    for trial in 0..100 {
        let cx = 188_500_000 + rng.range_i32(-50_000, 50_000);
        let cy = 140_500_000 + rng.range_i32(-50_000, 50_000);
        let hw = rng.range_i32(200, 5_000);
        let hh = rng.range_i32(200, 5_000);

        let ccw = vec![
            RawCoord::new(cx - hw, cy - hh),
            RawCoord::new(cx + hw, cy - hh),
            RawCoord::new(cx + hw, cy + hh),
            RawCoord::new(cx - hw, cy + hh),
        ];
        let mut cw = ccw.clone();
        cw.reverse();

        let poly_ccw = NogoArea::polygon("ccw", ccw, true, None);
        let poly_cw = NogoArea::polygon("cw", cw, true, None);

        // Center is strictly inside regardless of winding order; far point is outside
        assert!(poly_ccw.contains_point(RawCoord::new(cx, cy)), "trial {trial}");
        assert!(poly_cw.contains_point(RawCoord::new(cx, cy)), "trial {trial}");
        assert!(!poly_ccw.contains_point(RawCoord::new(cx + hw * 3, cy + hh * 3)));
        assert!(!poly_cw.contains_point(RawCoord::new(cx + hw * 3, cy + hh * 3)));

        // Segment crossing center has positive distance inside, matching in both directions
        let d_fwd = poly_ccw
            .polygon
            .as_ref()
            .unwrap()
            .distance_within_polygon(cx - hw * 2, cy, cx + hw * 2, cy);
        let d_rev = poly_cw
            .polygon
            .as_ref()
            .unwrap()
            .distance_within_polygon(cx + hw * 2, cy, cx - hw * 2, cy);
        assert!(d_fwd > 0.0, "trial {trial} expected positive inside distance");
        assert!(
            (d_fwd - d_rev).abs() <= 2.0,
            "trial {trial} symmetric segment distance mismatch: {d_fwd} vs {d_rev}"
        );
    }
}

#[test]
fn antimeridian_polar_destination_and_graph_arena_overflow_blobs() {
    // Antimeridian & polar wrapping never yields out-of-range coordinates
    for (lon, lat, bearing, dist) in [
        (179.99, 0.0, 90.0, 50_000.0),
        (-179.99, 0.0, 270.0, 50_000.0),
        (10.0, 89.95, 0.0, 50_000.0),
        (10.0, -89.95, 180.0, 50_000.0),
    ] {
        let c = RawCoord::from_lon_lat(lon, lat);
        let (nl, nla) = destination(c.ilon, c.ilat, dist, bearing);
        assert!((0..360_000_000).contains(&nl), "lon out of range: {nl}");
        assert!((0..180_000_000).contains(&nla), "lat out of range: {nla}");
    }

    // Compact GraphArena handles blobs >= 65,535 bytes cleanly via overflow storage
    let mut arena = GraphArena::new();
    let n1 = arena.get_or_create_hollow(RawCoord::new(188_000_000, 140_000_000));
    let n2 = arena.get_or_create_hollow(RawCoord::new(188_001_000, 140_001_000));
    let huge = vec![0xABu8; 70_000];
    let huge_ref = arena.push_blob(&huge);
    let small_ref = arena.push_blob(&[1, 2, 3, 4]);
    let lid = arena.push_link_blobs(n1, n2, false, small_ref, huge_ref);

    assert_eq!(arena.link_description(arena.link(lid)), Some(&[1, 2, 3, 4][..]));
    assert_eq!(arena.link_geometry(arena.link(lid)).map(<[u8]>::len), Some(70_000));
    assert_eq!(arena.link_geometry(arena.link(lid)).unwrap()[69_999], 0xAB);
}

#[test]
fn graph_arena_interns_descriptions_and_reset_releases_memory() {
    assert_eq!(std::mem::size_of::<brouter_mapaccess::OsmNode>(), 20);
    assert_eq!(std::mem::size_of::<brouter_mapaccess::OsmLink>(), 24);

    let mut arena = GraphArena::new();
    let tag_a = b"highway=track;tracktype=grade2;surface=gravel";
    let tag_b = b"highway=cycleway;surface=asphalt";

    let first_a = arena.push_interned_blob(tag_a);
    let first_b = arena.push_interned_blob(tag_b);
    assert!(first_a.interned_id().is_some());
    assert!(first_b.interned_id().is_some());
    assert_ne!(first_a.interned_id(), first_b.interned_id());
    for _ in 0..500 {
        assert_eq!(arena.push_interned_blob(tag_a), first_a);
        assert_eq!(arena.push_interned_blob(tag_b), first_b);
    }
    let stats_before = arena.memory_stats();
    assert!(
        stats_before.blobs_bytes < 512,
        "repeated interned tags must not duplicate bytes in arena.blobs (got {} bytes)",
        stats_before.blobs_bytes
    );

    // Small `NodesCache::reset_graph` clears in place and advances arena generation;
    // large arenas (> 4 MiB) release backing buffers back to zero.
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let mut cache = NodesCache::new(Arc::new(mem), lookups.lookup_version, false);
    let mut way_eval = brouter_expressions::WayEvaluator::new(profile);
    cache
        .load_tile_for(coords[0].ilon, coords[0].ilat, &mut way_eval, None, false)
        .expect("load tile");
    let gen_before = cache.arena.generation();
    assert!(cache.arena.node_count() > 0);
    cache.reset_graph();
    assert_eq!(cache.arena.node_count(), 0);
    assert_ne!(
        cache.arena.generation(),
        gen_before,
        "reset_graph must advance arena generation to invalidate evaluator ID cache"
    );

    // Push > 4 MiB into the arena and confirm reset_graph releases backing buffers.
    let big = vec![0x5Au8; 5 * 1024 * 1024];
    let _ = cache.arena.push_blob(&big);
    assert!(cache.arena.memory_stats().total_bytes() > 4 * 1024 * 1024);
    cache.reset_graph();
    assert_eq!(
        cache.arena.memory_stats().total_bytes(),
        0,
        "reset_graph must drop arena capacity once it exceeds the 4 MiB reuse threshold"
    );
}

#[test]
fn compact_trace_and_admissible_pass2_match_exact_dijkstra_cost() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let source: Arc<dyn brouter_mapaccess::SegmentSource> = Arc::new(mem);

    // Compare greedy Pass 1 + admissible Pass 2 (`pass1=4.0, pass2=0.0` like gravel.brf)
    // against pure single-pass optimal search (`pass1=-1, pass2=0`).
    let mut overrides_greedy = HashMap::new();
    overrides_greedy.insert("pass1coefficient".to_owned(), "4.0".to_owned());
    overrides_greedy.insert("pass2coefficient".to_owned(), "0.0".to_owned());
    let profile_greedy = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &overrides_greedy,
        )
        .expect("greedy profile"),
    );

    let mut overrides_exact = HashMap::new();
    overrides_exact.insert("pass1coefficient".to_owned(), "-1".to_owned());
    overrides_exact.insert("pass2coefficient".to_owned(), "0.0".to_owned());
    let profile_exact = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &overrides_exact,
        )
        .expect("exact profile"),
    );

    let mut req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[6]),
    ]);
    req.format = OutputFormat::GeoJson;

    let out_greedy = RoutingEngine::new(Arc::clone(&source), profile_greedy)
        .route(&req)
        .expect("greedy multi-pass route");
    let out_exact = RoutingEngine::new(source, profile_exact)
        .route(&req)
        .expect("exact route");

    let t_greedy = out_greedy.track.as_ref().expect("track");
    let t_exact = out_exact.track.as_ref().expect("track");
    assert_eq!(t_greedy.cost, t_exact.cost, "multi-pass cost must match exact optimum");
    assert_eq!(
        t_greedy.distance, t_exact.distance,
        "multi-pass distance must match exact optimum"
    );
}

type SyntheticEdge<'a> = (usize, usize, &'a [u8], &'a [(RawCoord, i16)]);

fn build_synthetic_rd5(
    lookups: &LookupMetadata,
    coords: &[RawCoord],
    elevs: &[i16],
    edges: &[SyntheticEdge<'_>],
    restrictions: &[(usize, bool, i16, RawCoord, RawCoord)],
    node_tags: &[(usize, &[u8])],
) -> MemorySegmentSource {
    let divisor = 32;
    let lon_deg = 188;
    let lat_deg = 140;
    let lon_idx = lon_deg * divisor + 23;
    let lat_idx = lat_deg * divisor;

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
            let node_trs: Vec<_> = restrictions
                .iter()
                .filter(|&&(via, ..)| via == orig)
                .collect();
            for &&(_, is_positive, exceptions, from_c, to_c) in &node_trs {
                w.write_bool(true);
                w.write_i16(exceptions);
                w.write_bool(is_positive);
                w.write_i32(from_c.ilon);
                w.write_i32(from_c.ilat);
                w.write_i32(to_c.ilon);
                w.write_i32(to_c.ilat);
            }
            w.write_bool(false);
            w.write_i16(elevs[orig]);
            w.write_var_bytes(
                node_tags
                    .iter()
                    .find(|&&(idx, _)| idx == orig)
                    .map(|&(_, tags)| tags),
            );

            for &(u, v, tags, transfers) in edges {
                if u == orig {
                    let tc = coords[v];
                    let ph = w.write_size_placeholder();
                    w.write_var_i32(tc.ilon - c.ilon);
                    w.write_var_i32(tc.ilat - c.ilat);
                    w.write_mode_and_desc(false, Some(tags));
                    let mut prev_c = c;
                    let mut prev_e = elevs[orig];
                    for &(tn_c, tn_e) in transfers {
                        w.write_var_i32(tn_c.ilon - prev_c.ilon);
                        w.write_var_i32(tn_c.ilat - prev_c.ilat);
                        w.write_var_i32(i32::from(tn_e) - i32::from(prev_e));
                        prev_c = tn_c;
                        prev_e = tn_e;
                    }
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

    let encoded = builder.finish().encode().unwrap();
    let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
    let sub_idx = 23usize;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[sub_idx] = Some(encoded);
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);
    mem
}

fn strict_oneway_profile(lookups: &Arc<LookupMetadata>) -> Arc<CompiledProfile> {
    let src = "\
---context:global
assign validForBikes = true
assign considerTurnRestrictions = true
assign turnInstructionMode = 0
---context:way
assign costfactor =
  if and oneway=yes reversedirection=yes then 10000
  else if highway=residential|cycleway then 1.0
  else 10000
assign turncost = 0
---context:node
assign initialcost = 0
";
    Arc::new(
        CompiledProfile::compile("strict_oneway", src, Arc::clone(lookups), &HashMap::new(), false)
            .expect("compile strict_oneway"),
    )
}

#[test]
fn same_segment_oneway_loop_and_coincident_snap_and_endpoint_message_coords() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Square ring 0 -> 1 -> 2 -> 3 -> 0 where 0 -> 1 is strict oneway=yes
    let coords = [
        RawCoord::new(base_lon + 2_000, base_lat + 2_000), // 0: SW
        RawCoord::new(base_lon + 6_000, base_lat + 2_000), // 1: SE
        RawCoord::new(base_lon + 6_000, base_lat + 5_000), // 2: NE
        RawCoord::new(base_lon + 2_000, base_lat + 5_000), // 3: NW
    ];
    let elevs = [400i16; 4];

    let mut ld_ow = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_ow);
    lookups.way.add_tag_to_data("oneway", "yes", &mut ld_ow);
    let ow_tags = lookups.way.encode(&ld_ow).unwrap();

    let mut ld_bi = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_bi);
    let bi_tags = lookups.way.encode(&ld_bi).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &ow_tags, &[]),
        (1, 2, &bi_tags, &[]),
        (2, 3, &bi_tags, &[]),
        (3, 0, &bi_tags, &[]),
    ];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    // Start downstream (75%) and end upstream (25%) on the oneway edge 0 -> 1:
    // must loop around 1 -> 2 -> 3 -> 0 and re-enter 0 -> 1 to reach end.
    let start = RawCoord::new(base_lon + 5_000, base_lat + 2_000);
    let end = RawCoord::new(base_lon + 3_000, base_lat + 2_000);
    let req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", start),
        WaypointInput::from_coord("to", end),
    ]);
    let out = engine.route(&req).expect("oneway loop around block must succeed");
    let track = out.track.expect("track");
    assert!(track.nodes.iter().any(|n| n.coord == coords[2]), "must loop via NE corner");
    assert!(track.nodes.iter().any(|n| n.coord == coords[3]), "must loop via NW corner");

    // Snapped endpoint MessageData.lon/lat must match the snapped destination coordinate, not graph vertex
    let last = track.nodes.last().expect("last node");
    let last_msg = last.message.as_ref().expect("last message");
    assert_eq!(RawCoord::new(last_msg.lon, last_msg.lat), last.coord);
    assert_eq!(last.coord, end);

    // Coincident waypoints right at endpoint coords[1] of an ISOLATED 2-node oneway edge
    // (no bidirectional side edge that could win the heading tie).
    let iso_coords = [coords[0], coords[1]];
    let iso_elevs = [400i16, 420];
    let iso_edges: &[SyntheticEdge<'_>] = &[(0, 1, &ow_tags, &[])];
    let iso_mem = build_synthetic_rd5(&lookups, &iso_coords, &iso_elevs, iso_edges, &[], &[]);
    let iso_engine = RoutingEngine::new(Arc::new(iso_mem), strict_oneway_profile(&lookups));
    let req_zero = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", iso_coords[1]),
        WaypointInput::from_coord("to", iso_coords[1]),
    ]);
    let zero_track = iso_engine
        .route(&req_zero)
        .expect("coincident snap on isolated oneway endpoint must succeed")
        .track
        .expect("track");
    assert_eq!(zero_track.nodes.len(), 1);
    assert_eq!(zero_track.nodes[0].coord, iso_coords[1]);
    assert_eq!(zero_track.nodes[0].selev, 420);
    let z_msg = zero_track.nodes[0].message.as_ref().expect("message");
    assert_eq!(RawCoord::new(z_msg.lon, z_msg.lat), iso_coords[1]);
}

#[test]
fn parallel_start_edges_prefer_same_segment_arrival_on_radius_tie() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Two parallel edges between 0 and 1: one bowing north, one bowing south.
    let coords = [
        RawCoord::new(base_lon + 2_000, base_lat + 5_000),
        RawCoord::new(base_lon + 6_000, base_lat + 5_000),
    ];
    let elevs = [400i16, 400];
    let north_mid = RawCoord::new(base_lon + 4_000, base_lat + 7_000);
    let south_mid = RawCoord::new(base_lon + 4_000, base_lat + 3_000);

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    let tags = lookups.way.encode(&ld).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &tags, &[(north_mid, 400)]),
        (0, 1, &tags, &[(south_mid, 400)]),
    ];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    // Start at coords[0] (matches BOTH parallel edges at radius 0), end at north_mid or south_mid.
    for target_mid in [north_mid, south_mid] {
        let req = RoutingRequest::new(vec![
            WaypointInput::from_coord("from", coords[0]),
            WaypointInput::from_coord("to", target_mid),
        ]);
        let track = engine
            .route(&req)
            .expect("parallel start edge reaching target_mid must be chosen on tie")
            .track
            .unwrap();
        assert_eq!(track.nodes.last().unwrap().coord, target_mid);
    }
}

#[test]
fn inverse_routing_falls_back_to_forward_on_asymmetric_node_access() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // 0 --(cycleway, nodeaccessgranted=1)--> 1 (barrier=gate) --(residential, nodeaccessgranted=0)--> 2
    // Forward traversal reaches node 1 from cycleway (granted=1 -> allowed); inverse search reaches
    // node 1 from residential (granted=0 -> blocked), so inverse search fails and must fall back to forward!
    let coords = [
        RawCoord::new(base_lon + 2_000, base_lat + 5_000),
        RawCoord::new(base_lon + 5_000, base_lat + 5_000),
        RawCoord::new(base_lon + 8_000, base_lat + 5_000),
    ];
    let elevs = [400i16; 3];

    let mut ld_cw = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld_cw);
    let cw_tags = lookups.way.encode(&ld_cw).unwrap();

    let mut ld_res = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
    let res_tags = lookups.way.encode(&ld_res).unwrap();

    let mut ld_gate = lookups.node.new_lookup_data();
    lookups.node.add_tag_to_data("barrier", "gate", &mut ld_gate);
    let gate_tags = lookups.node.encode(&ld_gate).unwrap();

    let divisor = 32;
    let lon_idx = 188 * divisor + 23;
    let lat_idx = 140 * divisor;
    let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_by_key(|&(id, _)| id);

    let edges: &[(usize, usize, &[u8])] = &[(0, 1, &cw_tags), (1, 2, &res_tags)];
    for &(_, orig) in &order {
        let c = coords[orig];
        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(elevs[orig]);
            w.write_var_bytes(if orig == 1 { Some(&gate_tags) } else { None });
            for &(u, v, tags) in edges {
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
    let encoded = builder.finish().encode().unwrap();
    let tile_idx = 15usize; // (188 % 5) * 5 + (140 % 5)
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[23] = Some(encoded);
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);

    let src = "\
---context:global
assign validForBikes = true
assign inverseRouting = true
---context:way
assign costfactor = if highway=cycleway|residential then 1.0 else 10000
assign nodeaccessgranted = highway=cycleway
---context:node
assign initialcost = if and barrier=gate not nodeaccessgranted=yes then 1000000 else 0
";
    let profile = Arc::new(
        CompiledProfile::compile("inv_asym", src, Arc::clone(&lookups), &HashMap::new(), false)
            .expect("compile inv_asym"),
    );
    let engine = RoutingEngine::new(Arc::new(mem), profile);
    let req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[2]),
    ]);
    let track = engine
        .route(&req)
        .expect("inverse search failing on asymmetric node access must fall back to forward search")
        .track
        .unwrap();
    assert!(track.nodes.iter().any(|n| n.coord == coords[1]));
    assert_eq!(track.nodes.last().unwrap().coord, coords[2]);
}

#[test]
fn inverse_routing_produces_forward_telemetry_and_populated_indices() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let mut ov = HashMap::new();
    ov.insert("inverseRouting".to_owned(), "1".to_owned());
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &ov,
        )
        .expect("inverse trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let engine = RoutingEngine::new(Arc::new(mem), profile);

    let mut req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("via", coords[3]),
        WaypointInput::from_coord("to", coords[6]),
    ]);
    req.format = OutputFormat::GeoJson;
    let out = engine.route(&req).expect("inverse route");
    let track = out.track.expect("track");

    assert!(track.total_seconds() > 0, "expected positive duration, got {}", track.total_seconds());
    assert!(track.energy > 0, "expected positive energy, got {}", track.energy);
    assert_eq!(track.nodes.first().unwrap().time(), 0.0);
    assert!(track.nodes.last().unwrap().time() > 0.0);
    assert!(track.contains_node(coords[3].pack_id()), "final track indices must be built");

    let json: serde_json::Value = serde_json::from_str(&out.formatted).expect("valid geojson");
    assert!(
        json["features"][0]["properties"]["times"].is_array(),
        "GeoJSON must emit forward times array under inverseRouting"
    );
}

#[test]
fn detail_replay_enforces_turn_restriction_on_start_triangle() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Triangle (0, 1, 2) + tail (2, 3) with turn restriction forbidding 1 -> 0 -> 2.
    // Start is on (0, 1) much closer to 0 than to 1 so opposite start direction has lower cost.
    let coords = [
        RawCoord::new(base_lon + 2_000, base_lat + 2_000), // 0: start1
        RawCoord::new(base_lon + 6_000, base_lat + 2_000), // 1: start2
        RawCoord::new(base_lon + 4_000, base_lat + 5_000), // 2: apex
        RawCoord::new(base_lon + 4_000, base_lat + 7_000), // 3: end
    ];
    let elevs = [400i16; 4];

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld);
    let tags = lookups.way.encode(&ld).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &tags, &[]),
        (1, 2, &tags, &[]),
        (0, 2, &tags, &[]),
        (2, 3, &tags, &[]),
    ];
    // Forbid turning from 1 through 0 onto 2
    let restrictions = [(0usize, false, 0i16, coords[1], coords[2])];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &restrictions, &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    let start = RawCoord::new(base_lon + 2_400, base_lat + 2_000);
    let req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", start),
        WaypointInput::from_coord("to", coords[3]),
    ]);
    let track = engine.route(&req).expect("triangle route").track.unwrap();
    assert!(
        track.nodes.iter().any(|n| n.coord == coords[1]),
        "detail replay must follow legal path via coords[1] instead of jumping forbidden 1->0->2"
    );
    assert!(
        !track.nodes.iter().any(|n| n.coord == coords[0]),
        "route must not cross forbidden turn 1 -> 0 -> 2"
    );
}

#[test]
fn nogo_snapped_cleanup_and_same_segment_nogo_accuracy() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Straight horizontal road 0 -> 1 -> 2
    let coords = [
        RawCoord::new(base_lon + 1_000, base_lat + 5_000),
        RawCoord::new(base_lon + 7_000, base_lat + 5_000),
        RawCoord::new(base_lon + 10_000, base_lat + 5_000),
    ];
    let elevs = [400i16; 3];
    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    let tags = lookups.way.encode(&ld).unwrap();
    let edges: &[SyntheticEdge<'_>] = &[(0, 1, &tags, &[]), (1, 2, &tags, &[])];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    // (a) Start click is OUTSIDE a hard nogo circle (south of the road) while its snapped
    //     crosspoint on the road lands INSIDE the circle: clean_nogo_list must use crosspoint.
    let mut req_snapped = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", RawCoord::new(base_lon + 2_000, base_lat + 4_500)),
        WaypointInput::from_coord("to", coords[2]),
    ]);
    req_snapped.nogos.push(NogoArea::circle(
        "covers_road_not_click",
        RawCoord::new(base_lon + 2_000, base_lat + 5_000),
        30.0,
        None,
    ));
    engine
        .route(&req_snapped)
        .expect("start snapping inside hard nogo must clean that nogo even if raw click is outside");

    // (b) Same-segment route [2_000 -> 4_000] with a hard nogo strictly PAST end_cp (at 6_000):
    //     must succeed without being killed by the tail beyond end_cp.
    let seg_start = RawCoord::new(base_lon + 2_000, base_lat + 5_000);
    let seg_end = RawCoord::new(base_lon + 4_000, base_lat + 5_000);
    let base_same_req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", seg_start),
        WaypointInput::from_coord("to", seg_end),
    ]);
    let base_track = engine.route(&base_same_req).expect("base same-seg").track.unwrap();

    let mut req_post_hard = base_same_req.clone();
    req_post_hard.nogos.push(NogoArea::circle(
        "past_end",
        RawCoord::new(base_lon + 6_000, base_lat + 5_000),
        30.0,
        None,
    ));
    let post_hard_track = engine
        .route(&req_post_hard)
        .expect("hard nogo beyond end_cp on same segment must not block route")
        .track
        .unwrap();
    assert_eq!(post_hard_track.cost, base_track.cost);

    // (c) Same-segment soft nogo covering the middle [2_500..3_500] must be charged once, not twice.
    let mut req_soft = base_same_req;
    req_soft.nogos.push(NogoArea::circle(
        "mid_soft",
        RawCoord::new(base_lon + 3_000, base_lat + 5_000),
        20.0,
        Some(10.0),
    ));
    let soft_track = engine.route(&req_soft).expect("soft same-seg").track.unwrap();
    let delta_cost = soft_track.cost - base_track.cost;
    // Circle diameter is 40 m * weight 10 = ~400 (double-charging would give ~800)
    assert!(
        (360..=440).contains(&delta_cost),
        "expected single soft nogo penalty ~400, got {delta_cost}"
    );
}

#[test]
fn point_info_interpolates_curved_transfer_node_elevation() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    let coords = [
        RawCoord::new(base_lon + 2_000, base_lat + 2_000),
        RawCoord::new(base_lon + 6_000, base_lat + 2_000),
    ];
    let elevs = [400i16, 400];
    let hill_peak = RawCoord::new(base_lon + 4_000, base_lat + 4_000);
    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    let tags = lookups.way.encode(&ld).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[(0, 1, &tags, &[(hill_peak, 800)])];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    let info = engine.point_info(hill_peak, 250.0).expect("point_info");
    assert_eq!(
        info.selev, 800,
        "point_info must interpolate transfer-node elevation (800), not straight endpoint line (400)"
    );
}

#[test]
fn direct_only_route_requires_no_map_tiles_and_autochoose_override() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = strict_oneway_profile(&lookups); // has turnInstructionMode = 0

    // Explicit AutoChoose must resolve to OsmAndStyle even when profile defaults to 0
    let mut wp0 = WaypointInput::from_lon_lat("a", 8.72, 50.00);
    wp0.is_direct = true;
    let mut wp1 = WaypointInput::from_lon_lat("b", 8.73, 50.01);
    wp1.is_direct = true;
    let mut req = RoutingRequest::new(vec![wp0, wp1]);
    req.turn_instruction_mode = Some(TurnInstructionMode::AutoChoose);

    let cfg = RoutingConfig::from_profile(&profile, &req);
    assert_eq!(cfg.turn_instruction_mode, TurnInstructionMode::OsmAndStyle);

    // Direct-only route must succeed against an empty SegmentSource without failing on missing .rd5
    let engine = RoutingEngine::new(Arc::new(MemorySegmentSource::new()), profile);
    let out = engine.route(&req).expect("direct-only route must not require .rd5 tiles");
    let track = out.track.expect("track");
    assert_eq!(track.nodes.len(), 2);
    assert!(track.distance > 1000);
}

#[derive(Debug)]
struct CountingSegmentSource<S> {
    inner: S,
    sub_tile_reads: AtomicUsize,
}

impl<S: SegmentSource> CountingSegmentSource<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            sub_tile_reads: AtomicUsize::new(0),
        }
    }

    fn take_reads(&self) -> usize {
        self.sub_tile_reads.swap(0, Ordering::SeqCst)
    }
}

impl<S: SegmentSource> SegmentSource for CountingSegmentSource<S> {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn open_physical_file(
        &self,
        base_name: &str,
        expected_lookup_version: Option<i16>,
    ) -> MapResult<Option<Arc<PhysicalFile>>> {
        self.inner
            .open_physical_file(base_name, expected_lookup_version)
    }

    fn open_osm_file(
        &self,
        lon_degree: i32,
        lat_degree: i32,
        expected_lookup_version: Option<i16>,
    ) -> MapResult<Option<Arc<OsmFile>>> {
        self.inner
            .open_osm_file(lon_degree, lat_degree, expected_lookup_version)
    }

    fn read_tile(
        &self,
        osmf: &Arc<OsmFile>,
        sub_idx: usize,
    ) -> MapResult<Option<Arc<DecodedTile>>> {
        self.sub_tile_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_tile(osmf, sub_idx)
    }
}

#[test]
fn alternatives_skip_intermediate_replay_and_avoid_tile_reloads() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // 4 parallel corridors between hub 1 (west) and hub 6 (east), with start stub 0->1 and
    // end stub 6->7 so every corridor consists of interior edges subject to ref_track penalties:
    //   0 -> 1 -> 2 -> 6 -> 7 (corridor 0: shortest, cycleway)
    //   0 -> 1 -> 3 -> 6 -> 7 (corridor 1: second, with curved transfer node)
    //   0 -> 1 -> 4 -> 6 -> 7 (corridor 2: third)
    //   0 -> 1 -> 5 -> 6 -> 7 (corridor 3: fourth)
    let coords = [
        RawCoord::new(base_lon + 1_000, base_lat + 10_000), // 0: start
        RawCoord::new(base_lon + 3_000, base_lat + 10_000), // 1: west hub
        RawCoord::new(base_lon + 10_000, base_lat + 10_200), // 2: corridor 0
        RawCoord::new(base_lon + 10_000, base_lat + 11_500), // 3: corridor 1
        RawCoord::new(base_lon + 10_000, base_lat + 8_000),  // 4: corridor 2
        RawCoord::new(base_lon + 10_000, base_lat + 12_800), // 5: corridor 3
        RawCoord::new(base_lon + 17_000, base_lat + 10_000), // 6: east hub
        RawCoord::new(base_lon + 19_000, base_lat + 10_000), // 7: end
    ];
    let elevs = [400i16; 8];
    let curve_pt = (RawCoord::new(base_lon + 6_500, base_lat + 11_300), 400i16);

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    let cw = lookups.way.encode(&ld).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &cw, &[]),
        (1, 2, &cw, &[]),
        (2, 6, &cw, &[]),
        (1, 3, &cw, &[curve_pt]),
        (3, 6, &cw, &[]),
        (1, 4, &cw, &[]),
        (4, 6, &cw, &[]),
        (1, 5, &cw, &[]),
        (5, 6, &cw, &[]),
        (6, 7, &cw, &[]),
    ];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let counting = Arc::new(CountingSegmentSource::new(mem));
    let source: Arc<dyn SegmentSource> = counting.clone();

    let empty = HashMap::new();
    let mut inv_ov = HashMap::new();
    inv_ov.insert("inverseRouting".to_owned(), "1".to_owned());

    let fwd_profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &empty,
        )
        .expect("trekking"),
    );
    let inv_profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &inv_ov,
        )
        .expect("trekking inverse"),
    );

    let mut fwd_corridors = Vec::new();
    let mut inv_corridors = Vec::new();

    for (profile, out_corridors) in [
        (&fwd_profile, &mut fwd_corridors),
        (&inv_profile, &mut inv_corridors),
    ] {
        let mut alt0_reads = 0usize;
        for alt_idx in 0u8..=3 {
            let mut req = RoutingRequest::new(vec![
                WaypointInput::from_coord("from", coords[0]),
                WaypointInput::from_coord("to", coords[7]),
            ]);
            req.alternative_idx = alt_idx;
            req.format = OutputFormat::GeoJson;

            let _ = counting.take_reads();
            let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(profile));
            let track = engine.route(&req).expect("alt route").track.unwrap();
            let reads = counting.take_reads();

            if alt_idx == 0 {
                assert!(reads > 0, "expected at least one sub-tile read for alt_idx=0");
                alt0_reads = reads;
            } else {
                assert_eq!(
                    reads, alt0_reads,
                    "alt_idx={alt_idx} must reuse woven graph without extra tile reloads"
                );
            }

            let mid_idx = (2..=5)
                .find(|&idx| track.nodes.iter().any(|n| n.coord == coords[idx]))
                .expect("route must traverse one of the 4 corridors");
            out_corridors.push(mid_idx);
        }
    }

    // All 4 distinct corridors must be discovered in ascending cost order in both directions
    assert_eq!(fwd_corridors, vec![2, 3, 4, 5]);
    assert_eq!(inv_corridors, vec![2, 3, 4, 5]);

    // Multi-waypoint with a Direct beeline leg must also avoid extra tile reloads across alts
    let mut wp_direct = WaypointInput::from_coord("direct_via", coords[7]);
    wp_direct.is_direct = true;
    let mut base_reads = 0usize;
    let mut direct_corridors = Vec::new();
    for alt_idx in 0u8..=2 {
        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_coord("from", coords[0]),
            wp_direct.clone(),
            WaypointInput::from_coord(
                "beeline_end",
                RawCoord::new(base_lon + 22_000, base_lat + 10_000),
            ),
        ]);
        req.alternative_idx = alt_idx;
        let _ = counting.take_reads();
        let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&fwd_profile));
        let track = engine.route(&req).expect("multi-wp direct alt").track.unwrap();
        let reads = counting.take_reads();
        assert_eq!(
            track.nodes.last().unwrap().coord,
            RawCoord::new(base_lon + 22_000, base_lat + 10_000)
        );
        let mid_idx = (2..=5)
            .find(|&idx| track.nodes.iter().any(|n| n.coord == coords[idx]))
            .expect("multi-wp leg 0 must traverse one of the 4 corridors");
        direct_corridors.push(mid_idx);
        if alt_idx == 0 {
            assert!(reads > 0, "expected at least one sub-tile read for multi-wp alt_idx=0");
            base_reads = reads;
        } else {
            assert_eq!(reads, base_reads);
        }
    }
    assert_eq!(direct_corridors, vec![2, 3, 4]);
}

#[test]
fn intermediate_inverse_alternative_falls_back_on_asymmetric_node_access() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Start stub 0 -> 1, end stub 5 -> 6, and 3 parallel corridors between hubs 1 and 5:
    //   Corridor A (cheapest, straight): 1 --(residential, granted=0)--> 2 (barrier=gate) --(cycleway, granted=1)--> 5
    //     Inverse search (5 -> 2 -> 1) approaches gate 2 from cycleway (granted=1 -> ALLOWED),
    //     but forward replay (1 -> 2 -> 5) approaches gate 2 from residential (granted=0 -> BLOCKED)!
    //   Corridor B (medium): 1 --(cycleway)--> 3 --(cycleway)--> 5
    //   Corridor C (longest): 1 --(cycleway)--> 4 --(cycleway)--> 5
    // For alternative_idx = 1 with inverseRouting = true:
    //   alt_idx = 0 must reject inverse Corridor A during lightweight forward validation, fall back
    //   to forward search (Corridor B), and record Corridor B in ref_tracks[0].
    //   alt_idx = 1 then penalizes Corridor B and returns Corridor C.
    let coords = [
        RawCoord::new(base_lon + 1_000, base_lat + 10_000), // 0: start
        RawCoord::new(base_lon + 3_000, base_lat + 10_000), // 1: west hub
        RawCoord::new(base_lon + 9_000, base_lat + 10_000), // 2: gate on corridor A
        RawCoord::new(base_lon + 9_000, base_lat + 11_500), // 3: corridor B
        RawCoord::new(base_lon + 9_000, base_lat + 13_000), // 4: corridor C
        RawCoord::new(base_lon + 15_000, base_lat + 10_000), // 5: east hub
        RawCoord::new(base_lon + 17_000, base_lat + 10_000), // 6: end
    ];
    let elevs = [400i16; 7];

    let mut ld_cw = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld_cw);
    let cw_tags = lookups.way.encode(&ld_cw).unwrap();

    let mut ld_res = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
    let res_tags = lookups.way.encode(&ld_res).unwrap();

    let mut ld_gate = lookups.node.new_lookup_data();
    lookups.node.add_tag_to_data("barrier", "gate", &mut ld_gate);
    let gate_tags = lookups.node.encode(&ld_gate).unwrap();

    let divisor = 32;
    let lon_idx = 188 * divisor + 23;
    let lat_idx = 140 * divisor;
    let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_by_key(|&(id, _)| id);

    let edges: &[(usize, usize, &[u8])] = &[
        (0, 1, &cw_tags),
        (1, 2, &res_tags),
        (2, 5, &cw_tags),
        (1, 3, &cw_tags),
        (3, 5, &cw_tags),
        (1, 4, &cw_tags),
        (4, 5, &cw_tags),
        (5, 6, &cw_tags),
    ];
    for &(_, orig) in &order {
        let c = coords[orig];
        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(elevs[orig]);
            w.write_var_bytes(if orig == 2 { Some(&gate_tags) } else { None });
            for &(u, v, tags) in edges {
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
    let encoded = builder.finish().encode().unwrap();
    let tile_idx = 15usize;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[23] = Some(encoded);
    tiles[tile_idx] = Some(subs);
    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut mem = MemorySegmentSource::new();
    mem.insert("E5_N50.rd5", rd5_bytes);

    let src = "\
---context:global
assign validForBikes = true
assign inverseRouting = true
---context:way
assign costfactor = if highway=cycleway|residential then 1.0 else 10000
assign nodeaccessgranted = highway=cycleway
---context:node
assign initialcost = if and barrier=gate not nodeaccessgranted=yes then 1000000 else 0
";
    let profile = Arc::new(
        CompiledProfile::compile("inv_asym_alt", src, Arc::clone(&lookups), &HashMap::new(), false)
            .expect("compile inv_asym_alt"),
    );
    let engine = RoutingEngine::new(Arc::new(mem), profile);

    let mut req0 = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[6]),
    ]);
    req0.alternative_idx = 0;
    let track0 = engine.route(&req0).expect("alt 0").track.unwrap();
    assert!(
        track0.nodes.iter().any(|n| n.coord == coords[3]),
        "alt 0 must fall back to Corridor B (node 3)"
    );

    let mut req1 = req0;
    req1.alternative_idx = 1;
    let track1 = engine.route(&req1).expect("alt 1").track.unwrap();
    assert!(
        track1.nodes.iter().any(|n| n.coord == coords[4]),
        "alt 1 must penalize Corridor B (recorded via fallback on alt 0) and choose Corridor C (node 4)"
    );
}

#[test]
fn alternatives_snapped_endpoint_excludes_unreached_terminal_graph_node() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Start stub 0 -> 1, then two ways to reach end_snap (midway on edge 2..3):
    //   Corridor A: 0 -> 1 -> 2 -> (snap end_snap on 2..3)  [stops before node 3]
    //   Corridor B: 0 -> 1 -> 3 -> (snap end_snap on 3..2)  [traverses edge 1 -> 3]
    // On alt 0, Corridor A wins; node 1 is in ref_tracks[0].node_set, node 2 is in node_set,
    // and node 3 is NOT reached so node 3 MUST NOT be in node_set.
    // On alt 1, interior edge (1 -> 2) is penalized so Corridor B (via edge 1 -> 3) wins.
    // Because node 1 IS in node_set while node 3 is NOT, edge (1 -> 3) must receive ZERO
    // ref_track penalty — proving `collect_guide_ref_nodes` did not falsely include `step.to` (3)!
    let coords = [
        RawCoord::new(base_lon + 1_000, base_lat + 10_000),  // 0: start
        RawCoord::new(base_lon + 3_000, base_lat + 10_000),  // 1: hub (visited on alt 0)
        RawCoord::new(base_lon + 11_000, base_lat + 10_000), // 2: west end of target edge
        RawCoord::new(base_lon + 13_000, base_lat + 10_000), // 3: east end of target edge (unreached on alt 0)
    ];
    let elevs = [400i16; 4];
    let end_snap = RawCoord::new(base_lon + 12_000, base_lat + 10_000);
    let detour_curve = (RawCoord::new(base_lon + 8_000, base_lat + 11_500), 400i16);

    let mut ld = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
    let cw = lookups.way.encode(&ld).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &cw, &[]),
        (1, 2, &cw, &[]),
        (2, 3, &cw, &[]),
        (1, 3, &cw, &[detour_curve]),
    ];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[]);
    let engine = RoutingEngine::new(Arc::new(mem), strict_oneway_profile(&lookups));

    let mut req0 = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", end_snap),
    ]);
    req0.alternative_idx = 0;
    let track0 = engine.route(&req0).expect("alt 0").track.unwrap();
    assert!(track0.nodes.iter().any(|n| n.coord == coords[2]));
    assert!(!track0.nodes.iter().any(|n| n.coord == coords[3]));

    let mut req1 = req0;
    req1.alternative_idx = 1;
    let track1 = engine.route(&req1).expect("alt 1").track.unwrap();
    assert!(
        track1.nodes.iter().any(|n| n.coord == coords[3]),
        "alt 1 must take detour via node 3"
    );

    // Compare cost against blocking node 2 with a hard nogo (so edge 1 -> 3 runs unpenalized)
    let mut req_ref = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", end_snap),
    ]);
    req_ref
        .nogos
        .push(NogoArea::circle("block_2", coords[2], 30.0, None));
    let track_ref = engine.route(&req_ref).expect("nogo ref").track.unwrap();
    assert_eq!(
        track1.cost, track_ref.cost,
        "edge (1 -> 3) on alt 1 must not receive a false ref_track penalty for unreached node 3"
    );
}

#[test]
fn bike_crossing_class_penalties_steer_astar_left_vs_right() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let cell = 1_000_000 / 32;
    let base_lon = (188 * 32 + 23) * cell;
    let base_lat = (140 * 32) * cell;

    // Diamond graph:
    //   0 (south) --[primary, prio=28]--> 1 (junction with estimated_crossing_class=4)
    //   1 --[turn LEFT (west), residential prio=10]--> 2 --[residential]--> 4 (north)
    //   1 --[turn RIGHT (east), residential prio=10]--> 3 --[residential]--> 4 (north)
    // Both left (0->1->2->4) and right (0->1->3->4) branches are geometrically symmetric.
    let coords = [
        RawCoord::new(base_lon + 10_000, base_lat + 2_000), // 0: start
        RawCoord::new(base_lon + 10_000, base_lat + 6_000), // 1: crossing junction
        RawCoord::new(base_lon + 6_000, base_lat + 6_000),  // 2: west (left turn)
        RawCoord::new(base_lon + 14_000, base_lat + 6_000), // 3: east (right turn)
        RawCoord::new(base_lon + 10_000, base_lat + 10_000), // 4: destination
    ];
    let elevs = [400i16; 5];

    let mut ld_prim = lookups.way.new_lookup_data();
    lookups
        .way
        .add_tag_to_data("highway", "primary", &mut ld_prim);
    let prim_tags = lookups.way.encode(&ld_prim).unwrap();

    let mut ld_res = lookups.way.new_lookup_data();
    lookups
        .way
        .add_tag_to_data("highway", "residential", &mut ld_res);
    let res_tags = lookups.way.encode(&ld_res).unwrap();

    let mut ld_cross = lookups.node.new_lookup_data();
    lookups
        .node
        .add_tag_to_data("highway", "crossing", &mut ld_cross);
    lookups
        .node
        .add_tag_to_data("estimated_crossing_class", "4", &mut ld_cross);
    let cross_tags = lookups.node.encode(&ld_cross).unwrap();

    let edges: &[SyntheticEdge<'_>] = &[
        (0, 1, &prim_tags, &[]),
        (1, 2, &res_tags, &[]),
        (1, 3, &res_tags, &[]),
        (2, 4, &res_tags, &[]),
        (3, 4, &res_tags, &[]),
    ];
    let mem = build_synthetic_rd5(&lookups, &coords, &elevs, edges, &[], &[(1, &cross_tags)]);
    let source: Arc<dyn brouter_mapaccess::SegmentSource> = Arc::new(mem);

    let make_profile = |left_cost: i32, right_cost: i32| {
        let src = format!(
            "\
---context:global
assign validForBikes = true
assign consider_crossing = true
assign crossing_Prio_H = 20
assign crossing_Prio_L = 15
assign cost_ToLeft_from_H_class4 = {left_cost}
assign cost_ToRight_from_H_class4 = {right_cost}
---context:way
assign costfactor = 1.0
assign turncost = 0
assign priorityclassifier = if highway=primary then 28 else 10
---context:node
assign initialcost = 0
"
        );
        Arc::new(
            CompiledProfile::compile(
                "crossing_test",
                &src,
                Arc::clone(&lookups),
                &HashMap::new(),
                false,
            )
            .expect("compile crossing profile"),
        )
    };

    let req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[4]),
    ]);

    // Penalize left turn heavily -> route must take right (east) branch through coords[3]
    let prof_right = make_profile(5000, 100);
    let track_right = RoutingEngine::new(Arc::clone(&source), prof_right)
        .route(&req)
        .expect("route right")
        .track
        .unwrap();
    assert!(
        track_right.nodes.iter().any(|n| n.coord == coords[3]),
        "heavy left crossing penalty must route via east branch (coords[3])"
    );
    assert!(
        !track_right.nodes.iter().any(|n| n.coord == coords[2]),
        "heavy left crossing penalty must avoid west branch (coords[2])"
    );

    // Penalize right turn heavily -> route must take left (west) branch through coords[2]
    let prof_left = make_profile(100, 5000);
    let track_left = RoutingEngine::new(Arc::clone(&source), prof_left)
        .route(&req)
        .expect("route left")
        .track
        .unwrap();
    assert!(
        track_left.nodes.iter().any(|n| n.coord == coords[2]),
        "heavy right crossing penalty must route via west branch (coords[2])"
    );
    assert!(
        !track_left.nodes.iter().any(|n| n.coord == coords[3]),
        "heavy right crossing penalty must avoid east branch (coords[3])"
    );
}

#[test]
fn cached_alternative_refs_match_independent_routes_byte_for_byte() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let source: Arc<dyn SegmentSource> = Arc::new(mem);
    let make_req = |alt_idx: u8| {
        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_coord("from", coords[0]),
            WaypointInput::from_coord("to", coords[6]),
        ]);
        req.alternative_idx = alt_idx;
        req.format = OutputFormat::GeoJson;
        req
    };

    let mut baseline = Vec::new();
    for alt_idx in 0u8..=2 {
        let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
        baseline.push(engine.route(&make_req(alt_idx)).expect("baseline alt"));
    }

    // Sequential alt0 -> alt1 -> alt2 reuses prior reference node sets.
    let mut refs: Option<AltRefCache> = None;
    for alt_idx in 0u8..=2 {
        let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
        let (out, next_refs) = engine
            .route_with_alt_refs(
                &make_req(alt_idx),
                Arc::new(AtomicBool::new(false)),
                refs.as_ref(),
            )
            .expect("cached alt");
        assert_eq!(
            out.formatted, baseline[alt_idx as usize].formatted,
            "alt {alt_idx}"
        );
        assert_eq!(out.file_name, baseline[alt_idx as usize].file_name);
        assert_eq!(out.mime_type, baseline[alt_idx as usize].mime_type);
        refs = next_refs;
        assert!(refs.is_some(), "clean alternatives should be cacheable");
    }

    // Requesting alt2 first stores refs for 0, 1 and 2; alt1 afterwards must match too.
    let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let (alt2_first, from_alt2) = engine
        .route_with_alt_refs(&make_req(2), Arc::new(AtomicBool::new(false)), None)
        .expect("alt2 first");
    assert_eq!(alt2_first.formatted, baseline[2].formatted);
    let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let (alt1_after, _) = engine
        .route_with_alt_refs(
            &make_req(1),
            Arc::new(AtomicBool::new(false)),
            from_alt2.as_ref(),
        )
        .expect("alt1 after alt2");
    assert_eq!(alt1_after.formatted, baseline[1].formatted);

    // Multi-waypoint with a Direct leg also reuses refs byte-identically.
    let direct_wp = {
        let mut wp = WaypointInput::from_coord("direct", coords[6]);
        wp.is_direct = true;
        wp
    };
    let end = RawCoord::new(coords[6].ilon + 3000, coords[6].ilat);
    let mut multi_req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        direct_wp,
        WaypointInput::from_coord("end", end),
    ]);
    multi_req.format = OutputFormat::GeoJson;
    let mut multi_baseline = Vec::new();
    for alt_idx in 0u8..=1 {
        multi_req.alternative_idx = alt_idx;
        let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
        multi_baseline.push(engine.route(&multi_req).expect("multi baseline"));
    }
    let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let (multi0, multi_refs) = engine
        .route_with_alt_refs(
            &RoutingRequest {
                alternative_idx: 0,
                ..multi_req.clone()
            },
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .expect("multi alt0");
    assert_eq!(multi0.formatted, multi_baseline[0].formatted);
    let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let (multi1, _) = engine
        .route_with_alt_refs(
            &RoutingRequest {
                alternative_idx: 1,
                ..multi_req.clone()
            },
            Arc::new(AtomicBool::new(false)),
            multi_refs.as_ref(),
        )
        .expect("multi alt1");
    assert_eq!(multi1.formatted, multi_baseline[1].formatted);

    // A via point inside a hard no-go area is dropped, so the route has fewer legs than the
    // request has gaps. References of that shape are reused; any other shape is ignored.
    let nogo_req = |alt_idx: u8| {
        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_coord("from", coords[0]),
            WaypointInput::from_coord("via", coords[3]),
            WaypointInput::from_coord("to", coords[6]),
        ]);
        req.nogos = vec![NogoArea::circle("nogo".to_owned(), coords[3], 15.0, None)];
        req.alternative_idx = alt_idx;
        req.format = OutputFormat::GeoJson;
        req
    };
    let route = |alt_idx: u8, refs: Option<&AltRefCache>| {
        RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile))
            .route_with_alt_refs(&nogo_req(alt_idx), Arc::new(AtomicBool::new(false)), refs)
            .expect("route around the dropped via point")
    };
    let (_, refs0) = route(0, None);
    let refs0 = refs0.expect("cacheable");
    assert_eq!(refs0.alternatives[0].len(), 1, "one leg after the drop");
    let expected = route(1, None).0.formatted;
    assert_eq!(route(1, Some(&refs0)).0.formatted, expected);
    let mut two_legs = refs0;
    two_legs.alternatives[0].push(Vec::new());
    assert_eq!(route(1, Some(&two_legs)).0.formatted, expected);
}

#[derive(Default)]
struct TestLegCache {
    inner: std::sync::Mutex<TestLegCacheInner>,
}

#[derive(Default)]
struct TestLegCacheInner {
    entries: HashMap<brouter_core::LegCacheKey, Arc<OsmTrack>>,
    hits: usize,
    misses: usize,
}

impl brouter_core::RoutingCache for TestLegCache {
    fn get_leg(&self, key: &brouter_core::LegCacheKey) -> Option<Arc<OsmTrack>> {
        let mut inner = self.inner.lock().unwrap();
        let hit = inner.entries.get(key).cloned();
        if hit.is_some() {
            inner.hits += 1;
        } else {
            inner.misses += 1;
        }
        hit
    }

    fn insert_leg(&self, key: brouter_core::LegCacheKey, track: Arc<OsmTrack>) {
        self.inner.lock().unwrap().entries.insert(key, track);
    }
}

#[test]
fn leg_cache_reuses_unchanged_later_legs_with_identical_output() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let source: Arc<dyn SegmentSource> = Arc::new(mem);
    let uncached = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let cache = Arc::new(TestLegCache::default());
    let cached = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile))
        .with_route_cache(Arc::clone(&cache) as Arc<dyn brouter_core::RoutingCache>);

    let req = RoutingRequest::new(vec![
        WaypointInput::from_coord("a", coords[0]),
        WaypointInput::from_coord("b", coords[1]),
        WaypointInput::from_coord("c", coords[5]),
    ]);
    let fresh = uncached.route(&req).expect("fresh");
    let via_cache = cached.route(&req).expect("cached");
    assert_eq!(via_cache.formatted, fresh.formatted);
    assert_eq!(via_cache.track.as_ref().map(|t| t.cost), fresh.track.as_ref().map(|t| t.cost));
    let counts = || {
        let inner = cache.inner.lock().unwrap();
        (inner.hits, inner.misses, inner.entries.len())
    };
    // The first leg starts from the graph woven for all points and is never cached.
    assert_eq!(counts(), (0, 1, 1), "only the later leg is cached");

    // Move the first point: the later leg hits.
    let mut req_edit = req.clone();
    req_edit.waypoints[0].coord = coords[2];
    let fresh_edit = uncached.route(&req_edit).expect("fresh edit");
    let cached_edit = cached.route(&req_edit).expect("cached edit");
    assert_eq!(cached_edit.formatted, fresh_edit.formatted);
    assert_eq!(counts(), (1, 1, 1));

    // Dropping the first point makes the remembered leg the first one, which must not use it.
    let mut req_first = req.clone();
    req_first.waypoints.remove(0);
    let fresh_first = uncached.route(&req_first).expect("fresh first leg");
    let cached_first = cached.route(&req_first).expect("cached first leg");
    assert_eq!(cached_first.formatted, fresh_first.formatted);
    assert_eq!(counts(), (1, 1, 1));

    // A different start heading only concerns the first leg.
    let mut req_heading = req.clone();
    req_heading.heading = Some(90);
    let fresh_heading = uncached.route(&req_heading).expect("fresh heading");
    let cached_heading = cached.route(&req_heading).expect("cached heading");
    assert_eq!(cached_heading.formatted, fresh_heading.formatted);
    assert_eq!(counts(), (2, 1, 1));

    // Same coordinates, different hard nogo must not reuse cached legs.
    let mut req_nogo = req.clone();
    req_nogo
        .nogos
        .push(NogoArea::circle("mid", coords[3], 120.0, None));
    let fresh_nogo = uncached.route(&req_nogo).expect("fresh nogo");
    let cached_nogo = cached.route(&req_nogo).expect("cached nogo");
    assert_eq!(cached_nogo.formatted, fresh_nogo.formatted);
    assert_eq!(counts(), (2, 2, 2), "a nogo change must miss");
}

/// The server numbers points by position ("from", "via1", …, "to"), so adding a point renames
/// the ones after it. Unchanged legs must still hit, and the output must carry the new names.
#[test]
fn leg_cache_hits_after_an_added_point_renumbers_the_others() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let source: Arc<dyn SegmentSource> = Arc::new(mem);
    let uncached = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
    let cache = Arc::new(TestLegCache::default());
    let cached = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile))
        .with_route_cache(Arc::clone(&cache) as Arc<dyn brouter_core::RoutingCache>);

    let request = |pts: &[RawCoord]| {
        let mut req = RoutingRequest::new(
            pts.iter()
                .enumerate()
                .map(|(i, &c)| {
                    let name = match i {
                        0 => "from".to_owned(),
                        i if i + 1 == pts.len() => "to".to_owned(),
                        i => format!("via{i}"),
                    };
                    WaypointInput::from_coord(name, c)
                })
                .collect(),
        );
        req.export_waypoints = true;
        req
    };
    let searched_legs = || cache.inner.lock().unwrap().entries.len();
    let check = |pts: &[RawCoord], new_legs: usize, what: &str| {
        let before = searched_legs();
        let req = request(pts);
        let fresh = uncached.route(&req).expect("fresh");
        let via_cache = cached.route(&req).expect("cached");
        assert_eq!(via_cache.formatted, fresh.formatted, "{what}");
        assert_eq!(searched_legs() - before, new_legs, "{what}");
        let names = |r: &brouter_core::RouteOutput| {
            r.track.as_ref().map(|t| {
                t.matched_waypoints
                    .iter()
                    .map(|w| w.name.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(names(&via_cache), names(&fresh), "{what}");
    };

    check(&[coords[0], coords[1], coords[5]], 1, "first request");
    // The former last point now faces the new one, which can turn its matched edge around, so
    // the leg that ends there is searched again besides the new one. Likewise for the point
    // before an inserted one.
    check(&[coords[0], coords[1], coords[5], coords[6]], 2, "appended point");
    check(
        &[coords[0], coords[1], coords[2], coords[5], coords[6]],
        2,
        "inserted point",
    );
    check(&[coords[0], coords[1], coords[5], coords[6]], 0, "deleted point");
}

/// Searching legs at the same time must not change the route, the reported error, or what the leg
/// cache stores, and a cached leg between two searched ones must stay in place.
#[test]
fn parallel_legs_give_the_same_route_as_one_after_the_other() {
    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (mem, coords) = build_three_corridor_rd5(&lookups);
    let source: Arc<dyn SegmentSource> = Arc::new(mem);
    // Legs the helper thread may take: none, one, or as many as it wants.
    let engine = |helper_legs: usize| {
        let asked = AtomicUsize::new(0);
        RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile)).with_leg_helper(Arc::new(
            move || {
                let allowed = asked.fetch_add(1, Ordering::Relaxed) < helper_legs;
                allowed.then(|| Box::new(()) as _)
            },
        ))
    };
    let request = |stops: &[usize]| {
        RoutingRequest::new(
            stops
                .iter()
                .map(|&i| WaypointInput::from_coord(format!("p{i}"), coords[i]))
                .collect(),
        )
    };

    let mut requests = Vec::new();
    for stops in [&[0, 6][..], &[0, 3, 6], &[0, 1, 5, 6, 2, 0]] {
        let plain = request(stops);
        let mut alternative = plain.clone();
        alternative.alternative_idx = 1;
        let mut heading = plain.clone();
        heading.heading = Some(90);
        let mut direct = plain.clone();
        direct.waypoints[0].is_direct = true;
        let mut nogo = plain.clone();
        nogo.nogos
            .push(NogoArea::circle("mid", coords[3], 120.0, None));
        requests.extend([plain, alternative, heading, direct, nogo]);
    }
    for (i, req) in requests.iter().enumerate() {
        let result = |helper_legs| {
            engine(helper_legs)
                .route(req)
                .map(|r| r.formatted)
                .map_err(|e| e.to_string())
        };
        let expected = result(0);
        for helper_legs in [1, usize::MAX] {
            assert_eq!(
                result(helper_legs),
                expected,
                "request {i}, {helper_legs} helper legs"
            );
        }
    }

    let cache = Arc::new(TestLegCache::default());
    let cached = engine(usize::MAX)
        .with_route_cache(Arc::clone(&cache) as Arc<dyn brouter_core::RoutingCache>);
    let entries = || cache.inner.lock().unwrap().entries.len();
    let first = request(&[0, 1, 5, 6, 2]);
    assert_eq!(
        cached.route(&first).expect("parallel").formatted,
        engine(0).route(&first).expect("sequential").formatted
    );
    assert_eq!(entries(), 3, "every leg but the first is stored");
    // Moving the last point keeps the legs in the middle.
    let edited = request(&[0, 1, 5, 6, 4]);
    assert_eq!(
        cached.route(&edited).expect("parallel").formatted,
        engine(0).route(&edited).expect("sequential").formatted
    );
    assert!(
        cache.inner.lock().unwrap().hits > 0,
        "unchanged legs are reused"
    );
}

/// Map tiles that the helper thread can only open once the request's own permit is free.
#[derive(Debug)]
struct NeedsFreePermit {
    inner: MemorySegmentSource,
    request_thread: std::thread::ThreadId,
    permit_free: Arc<AtomicBool>,
    helper_arrived: AtomicBool,
    helper_starved: AtomicBool,
}

/// Waits for `flag`, but not forever, so that a broken engine fails the test instead of hanging.
fn wait_for(flag: &AtomicBool) -> bool {
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !flag.load(Ordering::Relaxed) {
        if std::time::Instant::now() > give_up {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

impl SegmentSource for NeedsFreePermit {
    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn open_segment(&self, name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        if std::thread::current().id() != self.request_thread {
            self.helper_arrived.store(true, Ordering::Relaxed);
            if !wait_for(&self.permit_free) {
                self.helper_starved.store(true, Ordering::Relaxed);
            }
        }
        self.inner.open_segment(name)
    }
}

#[test]
fn waiting_for_the_helper_leg_frees_the_requests_own_permit() {
    struct Permit(Arc<AtomicBool>, bool);
    impl brouter_mapaccess::io_context::BlockingWaitYielder for Permit {
        fn release(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
        fn reacquire(&mut self, _: &AtomicBool, _: Option<std::time::Instant>) -> bool {
            self.0.store(false, Ordering::Relaxed);
            self.1
        }
    }

    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .expect("trekking"),
    );
    let (inner, coords) = build_three_corridor_rd5(&lookups);
    for permit_comes_back in [true, false] {
        let permit_free = Arc::new(AtomicBool::new(false));
        let source = Arc::new(NeedsFreePermit {
            inner: inner.clone(),
            request_thread: std::thread::current().id(),
            permit_free: Arc::clone(&permit_free),
            helper_arrived: AtomicBool::new(false),
            helper_starved: AtomicBool::new(false),
        });
        // The engine reads the clock at the start of every leg. Once it has asked for a helper, the
        // request waits there, so that it cannot finish all legs before the helper has one.
        let asked = Arc::new(AtomicBool::new(false));
        let clock = {
            let (source, asked) = (Arc::clone(&source), Arc::clone(&asked));
            move || {
                if asked.load(Ordering::Relaxed)
                    && std::thread::current().id() == source.request_thread
                {
                    assert!(wait_for(&source.helper_arrived));
                }
                0
            }
        };
        let _request = brouter_mapaccess::io_context::enter_request_io_context(
            Arc::new(AtomicBool::new(false)),
            None,
            Some(Box::new(Permit(Arc::clone(&permit_free), permit_comes_back))),
        );
        let stops = [0, 3, 6].map(|i: usize| WaypointInput::from_coord(format!("p{i}"), coords[i]));
        let result = RoutingEngine::new(Arc::clone(&source) as Arc<dyn SegmentSource>, Arc::clone(&profile))
            .with_now_ms(Arc::new(clock))
            .with_leg_helper(Arc::new(move || {
                asked.store(true, Ordering::Relaxed);
                Some(Box::new(()))
            }))
            .route(&RoutingRequest::new(stops.to_vec()));
        assert!(!source.helper_starved.load(Ordering::Relaxed));
        assert!(!permit_free.load(Ordering::Relaxed), "the request asked for its permit back");
        match result {
            Ok(_) => assert!(permit_comes_back),
            Err(err) => assert!(!permit_comes_back && matches!(err, RoutingError::Cancelled)),
        }
    }
}

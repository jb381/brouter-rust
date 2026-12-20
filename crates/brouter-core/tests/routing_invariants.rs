//! Mathematical routing invariants, elevation post-check parity, direct beeline cost,
//! no-go commutativity/monotonicity, polygon geometry properties, and compact GraphArena safety.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_codec::MicroCacheBuilder;
use brouter_core::{
    MessageData, NogoArea, OsmTrack, OutputFormat, PathElement, RoutingEngine, RoutingRequest,
    WaypointInput,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{GraphArena, MemorySegmentSource, NodesCache, rd5_diff::write_rd5_container};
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
            way_key_values: Some(t.to_owned()),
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

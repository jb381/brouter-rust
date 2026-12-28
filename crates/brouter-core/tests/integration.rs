//! End-to-end integration tests for `brouter-core` over synthetic `.rd5` segments.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_codec::MicroCacheBuilder;
use brouter_core::{
    NogoArea, OutputFormat, RoutingEngine, RoutingRequest, TurnInstructionMode, WaypointInput,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{MemorySegmentSource, rd5_diff::write_rd5_container};
use brouter_util::RawCoord;

/// Builds a 6-node diamond road network inside tile E5_N50 (lon 8.72, lat 50.00):
///                  n_north (cycleway)
///                 /        \
///  n_start -- n_west      n_east -- n_end
///                 \        /
///                  n_south (residential detour)
fn build_diamond_rd5(lookups: &LookupMetadata) -> (MemorySegmentSource, [RawCoord; 6]) {
    let divisor = 32;
    let cell = 1_000_000 / divisor; // 31250
    let lon_deg = 188; // 8 deg E
    let lat_deg = 140; // 50 deg N
    let lon_sub = 23;
    let lat_sub = 0;
    let lon_idx = lon_deg * divisor + lon_sub;
    let lat_idx = lat_deg * divisor + lat_sub;
    let base_lon = lon_idx * cell;
    let base_lat = lat_idx * cell;

    let coords = [
        RawCoord::new(base_lon + 500, base_lat + 5000),   // 0: start
        RawCoord::new(base_lon + 2000, base_lat + 5000),  // 1: west junction
        RawCoord::new(base_lon + 6000, base_lat + 6500),  // 2: north (shorter cycleway)
        RawCoord::new(base_lon + 6000, base_lat + 3200),  // 3: south (slightly longer residential)
        RawCoord::new(base_lon + 10000, base_lat + 5000), // 4: east junction
        RawCoord::new(base_lon + 11500, base_lat + 5000), // 5: end
    ];

    let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);

    let mut ld_cw = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "cycleway", &mut ld_cw);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_cw);
    let cw_tags = lookups.way.encode(&ld_cw).unwrap();

    let mut ld_res = lookups.way.new_lookup_data();
    lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
    lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_res);
    let res_tags = lookups.way.encode(&ld_res).unwrap();

    let mut order: Vec<(u32, usize)> = coords
        .iter()
        .enumerate()
        .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
        .collect();
    order.sort_by_key(|&(id, _)| id);

    let elevs = [400i16, 400, 420, 440, 400, 400];
    let edges: &[(usize, usize, &[u8])] = &[
        (0, 1, &cw_tags),
        (1, 2, &cw_tags),
        (2, 4, &cw_tags),
        (1, 3, &res_tags),
        (3, 4, &res_tags),
        (4, 5, &cw_tags),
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
                    w.write_mode_and_desc(true, None);
                    w.inject_size(ph);
                }
            }
        }
        builder.finish_node(c.pack_id());
    }

    let encoded = builder.finish().encode().unwrap();
    let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
    let sub_idx = (lat_sub * divisor + lon_sub) as usize;
    let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut subs = vec![None; 1024];
    subs[sub_idx] = Some(encoded);
    tiles[tile_idx] = Some(subs);

    let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
    let mut src = MemorySegmentSource::new();
    src.insert("E5_N50.rd5", rd5_bytes);
    (src, coords)
}

#[test]
fn route_diamond_with_nogo_and_formats() {
    let lookups =
        Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .unwrap(),
    );

    let (src, coords) = build_diamond_rd5(&lookups);
    let engine = RoutingEngine::new(Arc::new(src), profile);

    // 1. Normal route: should prefer north cycleway (start -> west -> north -> east -> end)
    let mut req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[5]),
    ]);
    req.format = OutputFormat::GeoJson;
    req.turn_instruction_mode = Some(TurnInstructionMode::OsmAndStyle);

    let out = engine.route(&req).expect("route should succeed");
    let track = out.track.as_ref().unwrap();
    assert!(track.distance > 700, "dist={}", track.distance);
    assert!(
        track.nodes.iter().any(|n| n.coord == coords[2]),
        "should route via north cycleway"
    );
    let json: serde_json::Value =
        serde_json::from_str(&out.formatted).expect("valid GeoJSON output");
    assert_eq!(json["type"], "FeatureCollection");

    // 2. Place a hard nogo circle on the north node -> must detour via south!
    req.nogos
        .push(NogoArea::circle("block_north", coords[2], 100.0, None));
    req.format = OutputFormat::Gpx;
    let out_detour = engine.route(&req).expect("detour route should succeed");
    let detour_track = out_detour.track.as_ref().unwrap();
    assert!(
        detour_track.nodes.iter().any(|n| n.coord == coords[3]),
        "should reroute via south node when north is blocked"
    );
    assert!(out_detour.formatted.contains("<gpx"));
    assert!(out_detour.formatted.contains("<trkpt"));

    // 3. Alternative route (without nogo) -> alternativeidx=1 should take south!
    req.nogos.clear();
    req.alternative_idx = 1;
    req.format = OutputFormat::Kml;
    let out_alt = engine.route(&req).expect("alternative route should succeed");
    let alt_track = out_alt.track.as_ref().unwrap();
    assert!(
        alt_track.nodes.iter().any(|n| n.coord == coords[3]),
        "alternativeidx=1 should route via south"
    );
    assert!(out_alt.formatted.contains("<kml"));

    // 4. skip_format=true omits formatted payload while preserving track, mime_type, and file_name
    let mut skip_req = RoutingRequest::new(vec![
        WaypointInput::from_coord("from", coords[0]),
        WaypointInput::from_coord("to", coords[5]),
    ]);
    skip_req.format = OutputFormat::GeoJson;
    skip_req.turn_instruction_mode = Some(TurnInstructionMode::OsmAndStyle);
    skip_req.skip_format = true;

    let out_skip = engine.route(&skip_req).expect("skip_format route should succeed");
    assert!(out_skip.formatted.is_empty());
    assert_eq!(out_skip.mime_type, out.mime_type);
    assert_eq!(out_skip.file_name, out.file_name);
    let skip_track = out_skip.track.as_ref().unwrap();
    assert_eq!(skip_track.distance, track.distance);
    assert_eq!(skip_track.cost, track.cost);

    // 5. Roundtrip propagates skip_format=true through do_roundtrip -> do_routing
    let mut rt_req = RoutingRequest::new(vec![WaypointInput::from_coord("start", coords[0])]);
    rt_req.engine_mode = brouter_core::EngineMode::Roundtrip;
    rt_req.format = OutputFormat::GeoJson;
    rt_req.roundtrip_distance_m = Some(300.0);
    rt_req.roundtrip_points = Some(3);
    rt_req.skip_format = true;
    let out_rt = engine.route(&rt_req).expect("skip_format roundtrip should succeed");
    assert!(out_rt.formatted.is_empty());
    assert!(out_rt.track.as_ref().is_some_and(|t| t.distance > 0));

    // 6. points_info_with_cancel works with an empty RoutingRequest::new(Vec::new())
    let empty_req = RoutingRequest::new(Vec::new());
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let info_batch = engine.points_info_with_cancel(&[coords[0], coords[2]], &empty_req, cancel);
    assert_eq!(info_batch.len(), 2);
    assert!(info_batch.iter().all(Result::is_ok));
}

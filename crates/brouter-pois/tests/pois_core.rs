use std::collections::BTreeMap;
use std::sync::Arc;

use brouter_pois::*;

fn sample_record(id: u64, lon: f64, lat: f64, cat: PoiCategory, name: Option<&str>) -> PoiRecord {
    PoiRecord {
        osm_id: OsmId::new(OsmElementType::Node, id),
        lon_micro: (lon * 1_000_000.0).round() as i32,
        lat_micro: (lat * 1_000_000.0).round() as i32,
        category: cat,
        flags: POI_FLAG_PUMP,
        name: name.map(ToOwned::to_owned),
        detail: Some("bicycle · pump".to_owned()),
        opening_hours: Some("Mo-Fr 09:00-18:00".to_owned()),
        website: Some("https://example.org".to_owned()),
        phone: Some("+49 69 12345".to_owned()),
    }
}

#[test]
fn bpoi_codec_roundtrip_is_deterministic_and_validates_corruption() {
    let tile = TileCoord::parse_name("E8_N50").unwrap();
    let rec1 = sample_record(200, 8.681, 50.050, PoiCategory::Bike, Some("Radhaus Mitte"));
    let rec2 = sample_record(100, 8.680, 50.025, PoiCategory::FoodShop, Some("Rewe City"));
    let rec3 = sample_record(300, 8.680, 50.090, PoiCategory::Water, None);

    let input_a = BpoiTileInput {
        tile,
        built_at: 1_780_000_000,
        source_timestamp: 1_779_999_000,
        coverage: CoverageMask::FULL,
        records: vec![rec1.clone(), rec2.clone(), rec3.clone()],
        compress: true,
    };
    // Reverse input order — encoded bytes must be bit-for-bit identical!
    let input_b = BpoiTileInput {
        records: vec![rec3, rec1, rec2],
        ..input_a.clone()
    };

    let (bytes_a, hdr_a) = encode_bpoi_tile(&input_a).unwrap();
    let (bytes_b, hdr_b) = encode_bpoi_tile(&input_b).unwrap();
    assert_eq!(bytes_a, bytes_b);
    assert_eq!(hdr_a, hdr_b);
    assert_eq!(hdr_a.record_count, 3);
    assert!(hdr_a.is_zlib());

    let decoded = decode_bpoi_tile(&bytes_a, true).unwrap();
    assert_eq!(decoded.tile, tile);
    assert_eq!(decoded.coverage, CoverageMask::FULL);
    assert_eq!(decoded.record_count(), 3);
    let recs = decoded.all_records().unwrap();
    assert_eq!(recs.len(), 3);
    // Stored record with None name keeps None (not baked fallback label)
    let water = recs.iter().find(|r| r.osm_id.id == 300).unwrap();
    assert_eq!(water.name, None);
    assert!(water.display_name().starts_with('B')); // capitalized detail fallback at presentation time

    // Flip a payload byte -> CRC mismatch must fail
    let mut bad_crc = bytes_a.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0x01;
    assert!(verify_bpoi_container(&bad_crc).is_err());
    assert!(decode_bpoi_tile(&bad_crc, false).is_err());

    // Trailing byte -> must fail
    let mut trailing = bytes_a.clone();
    trailing.push(0x00);
    assert!(verify_bpoi_container(&trailing).is_err());

    // Incompatible schema version -> IncompatibleSchema error
    let mut bad_schema = bytes_a.clone();
    bad_schema[12..16].copy_from_slice(&999u32.to_le_bytes());
    let new_crc = compute_bpoi_crc32(&bad_schema[..76], &bad_schema[80..]);
    bad_schema[76..80].copy_from_slice(&new_crc.to_le_bytes());
    assert!(matches!(
        verify_bpoi_container(&bad_schema),
        Err(PoiError::IncompatibleSchema { .. })
    ));

    // Unsupported flag bit -> must fail
    let mut bad_flag = bytes_a;
    bad_flag[8..12].copy_from_slice(&(1u32 << 5).to_le_bytes());
    let flag_crc = compute_bpoi_crc32(&bad_flag[..76], &bad_flag[80..]);
    bad_flag[76..80].copy_from_slice(&flag_crc.to_le_bytes());
    assert!(verify_bpoi_container(&bad_flag).is_err());
}

#[test]
fn tile_coords_handle_negative_hemispheres_and_world_edges() {
    assert_eq!(TileCoord::parse_name("W5_S10").unwrap().name(), "W5_S10");
    assert_eq!(TileCoord::parse_name("E0_N0.bpoi").unwrap().name(), "E0_N0");
    assert!(TileCoord::parse_name("W0_N0").is_err());
    assert!(TileCoord::parse_name("E05_N50").is_err());
    assert!(TileCoord::parse_name("../E8_N50").is_err());
    assert!(TileCoord::parse_name("E180_N50").is_err());

    // Negative coordinate floor semantics: -0.5 belongs to W1
    let (tile, cell) = TileCoord::from_micro(-500_000, -250_000).unwrap();
    assert_eq!(tile, TileCoord::new(-1, -1).unwrap());
    assert_eq!(tile.name(), "W1_S1");
    assert!(cell < 1024);

    // +180, +90 world boundaries clamp cleanly into E179_N89
    let (edge_tile, edge_cell) = TileCoord::from_micro(180_000_000, 90_000_000).unwrap();
    assert_eq!(edge_tile, TileCoord::new(179, 89).unwrap());
    assert_eq!(edge_cell, 1023);
}

#[test]
fn poly_rasterization_respects_holes_and_shared_borders() {
    // Region A: [8.0, 9.0] x [50.0, 51.0] with a hole in [8.25, 8.75] x [50.25, 50.75]
    let poly_a = parse_poly_str(
        "region_a\n\
         outer\n\
           8.0 50.0\n\
           9.0 50.0\n\
           9.0 51.0\n\
           8.0 51.0\n\
           8.0 50.0\n\
         END\n\
         !hole\n\
           8.25 50.25\n\
           8.75 50.25\n\
           8.75 50.75\n\
           8.25 50.75\n\
           8.25 50.25\n\
         END\n\
         END\n",
    )
    .unwrap();

    let masks = rasterize_polygons_to_masks(&[poly_a]);
    let tile = TileCoord::new(8, 50).unwrap();
    let mask = masks.get(&tile).expect("tile E8_N50 should be present");
    // Center cell (16, 16) is inside the hole -> MUST NOT be marked covered
    assert!(!mask.get(16 * 32 + 16));
    // Corner cell (2, 2) is cleanly outside the hole and inside outer -> MUST be covered
    assert!(mask.get(2 * 32 + 2));

    // Shared border between two adjacent regions meeting along x = 8.51 (inside cell column 16):
    // Cells cleanly inside either side are covered, while the straddling border cell (16, 16)
    // stays conservatively unverified so tiny gaps/slivers can never falsely suppress live fallback.
    let left = CoveragePolygon::from_bbox(
        "left",
        MapBounds {
            west: 8.0,
            south: 50.0,
            east: 8.51,
            north: 51.0,
        },
    )
    .unwrap();
    let right = CoveragePolygon::from_bbox(
        "right",
        MapBounds {
            west: 8.51,
            south: 50.0,
            east: 9.0,
            north: 51.0,
        },
    )
    .unwrap();
    let union_masks = rasterize_polygons_to_masks(&[left, right]);
    let union_mask = union_masks.get(&tile).unwrap();
    assert!(union_mask.get(16 * 32 + 10)); // cleanly inside left
    assert!(union_mask.get(16 * 32 + 20)); // cleanly inside right
    assert!(!union_mask.get(16 * 32 + 16)); // conservatively unverified on shared border
}

#[test]
fn bbox_enumeration_includes_exact_cell_boundary_east_and_north_edges() {
    // 8.03125 == 8 + 1/32° (exact boundary between cell 0 and cell 1).
    let bounds = MapBounds {
        west: 8.0,
        south: 50.0,
        east: 8.03125,
        north: 50.03125,
    };
    assert!(bounds.contains(8.03125, 50.03125));
    let req = required_cells_for_bbox(bounds);
    let tile = TileCoord::new(8, 50).unwrap();
    let mask = req.get(&tile).unwrap();
    let (_, edge_cell) = TileCoord::from_micro(8_031_250, 50_031_250).unwrap();
    assert!(
        mask.get(usize::from(edge_cell)),
        "cell owning exact east/north edge point must be enumerated"
    );
}

#[test]
fn query_rejects_mismatched_tile_crc_and_downgrades_no_relations_release() {
    let tile = TileCoord::new(8, 50).unwrap();
    let rec = sample_record(501, 8.25, 50.25, PoiCategory::Bike, Some("Shop"));
    let (bytes, hdr) = encode_bpoi_tile(&BpoiTileInput {
        tile,
        built_at: 1_780_000_000,
        source_timestamp: 1_779_999_000,
        coverage: CoverageMask::FULL,
        records: vec![rec],
        compress: true,
    })
    .unwrap();
    let decoded = Arc::new(decode_bpoi_tile(&bytes, true).unwrap());
    let mut tile_map = BTreeMap::new();
    tile_map.insert(tile, decoded);

    // 1. Mismatched CRC in manifest vs loaded tile -> downgrades to Uncovered
    let bad_crc_manifest = PoiManifest {
        format_version: BPOI_FORMAT_VERSION,
        release: "20261223-crc".into(),
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at: 1_780_000_000,
        source_timestamp: Some(1_779_999_000),
        supported_element_types: vec!["node".into(), "way".into(), "relation".into()],
        categories: PoiCategory::ALL.to_vec(),
        attribution: "© OpenStreetMap contributors".into(),
        sources: vec![],
        tiles: vec![PoiManifestTile {
            tile: tile.name(),
            state: TileState::Present,
            records: hdr.record_count,
            bytes: bytes.len() as u32,
            crc32: format!("{:08x}", hdr.crc32 ^ 0xffff_ffff),
            coverage: CoverageMask::FULL.to_hex(),
            source_timestamp: Some(1_779_999_000),
        }],
    };
    let src_bad = MemoryPoiSource::from_snapshot(
        PoiManifestSnapshot::from_manifest(bad_crc_manifest).unwrap(),
        tile_map.clone(),
    );
    let res_bad = execute_poi_query(
        &src_bad,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [8.2, 50.2, 8.3, 50.3],
                route_points: None,
            },
            categories: vec![PoiCategory::Bike],
            limit: None,
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_bad.coverage, PoiCoverage::Uncovered);

    // 2. Relation-disabled manifest (`["node", "way"]`) -> never certifies Complete
    let no_rel_manifest = PoiManifest {
        format_version: BPOI_FORMAT_VERSION,
        release: "20261223-norel".into(),
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at: 1_780_000_000,
        source_timestamp: Some(1_779_999_000),
        supported_element_types: vec!["node".into(), "way".into()],
        categories: PoiCategory::ALL.to_vec(),
        attribution: "© OpenStreetMap contributors".into(),
        sources: vec![],
        tiles: vec![PoiManifestTile {
            tile: tile.name(),
            state: TileState::Present,
            records: hdr.record_count,
            bytes: bytes.len() as u32,
            crc32: format!("{:08x}", hdr.crc32),
            coverage: CoverageMask::FULL.to_hex(),
            source_timestamp: Some(1_779_999_000),
        }],
    };
    // A clipped extract can contain valid records even with no certified cells.
    // These records must never suppress fallback, including on an empty search.
    let mut partial = no_rel_manifest.clone();
    partial.supported_element_types.push("relation".into());
    partial.tiles[0].coverage = CoverageMask::EMPTY.to_hex();
    let mut partial_tiles = tile_map.clone();
    Arc::make_mut(partial_tiles.get_mut(&tile).unwrap()).coverage = CoverageMask::EMPTY;
    let source = MemoryPoiSource::from_snapshot(
        PoiManifestSnapshot::from_manifest(partial).unwrap(),
        partial_tiles,
    );
    for (category, expected, count) in [
        (PoiCategory::Bike, PoiCoverage::Partial, 1),
        (PoiCategory::Water, PoiCoverage::Uncovered, 0),
    ] {
        let response = execute_poi_query(
            &source,
            &PoiQueryRequest {
                scope: PoiQueryScope::Bbox {
                    bounds: [8.2, 50.2, 8.3, 50.3],
                    route_points: None,
                },
                categories: vec![category],
                limit: None,
            },
            &PoiQueryLimits::default(),
        ).unwrap();
        assert_eq!(response.coverage, expected);
        assert_eq!(response.covered_cells, 0);
        assert_eq!(response.pois.len(), count);
    }

    let src_norel = MemoryPoiSource::from_snapshot(
        PoiManifestSnapshot::from_manifest(no_rel_manifest).unwrap(),
        tile_map,
    );
    let res_norel = execute_poi_query(
        &src_norel,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [8.2, 50.2, 8.3, 50.3],
                route_points: None,
            },
            categories: vec![PoiCategory::Bike],
            limit: None,
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_norel.coverage, PoiCoverage::Partial);

    let limits = PoiQueryLimits {
        max_projection_segments: 1,
        ..Default::default()
    };
    let request = PoiQueryRequest {
        scope: PoiQueryScope::Bbox {
            bounds: [8.2, 50.2, 8.3, 50.3],
            route_points: Some(vec![[8.2, 50.2, 0.0], [8.25, 50.25, 6500.0], [8.3, 50.3, 13000.0]]),
        },
        categories: vec![PoiCategory::Bike],
        limit: Some(1),
    };
    assert!(matches!(
        execute_poi_query(&src_norel, &request, &limits),
        Err(PoiError::LimitExceeded(_))
    ));
}

#[test]
fn query_distinguishes_verified_empty_cells_from_missing_present_tiles() {
    let empty_tile = TileCoord::new(8, 50).unwrap();
    let present_missing_tile = TileCoord::new(9, 50).unwrap();

    let manifest = PoiManifest {
        format_version: BPOI_FORMAT_VERSION,
        release: "20261223-test".into(),
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at: 1_780_000_000,
        source_timestamp: Some(1_779_999_000),
        supported_element_types: vec!["node".into(), "way".into(), "relation".into()],
        categories: PoiCategory::ALL.to_vec(),
        attribution: "© OpenStreetMap contributors".into(),
        sources: vec![],
        tiles: vec![
            PoiManifestTile {
                tile: empty_tile.name(),
                state: TileState::Empty,
                records: 0,
                bytes: 0,
                crc32: "00000000".into(),
                coverage: CoverageMask::FULL.to_hex(),
                source_timestamp: Some(1_779_999_000),
            },
            PoiManifestTile {
                tile: present_missing_tile.name(),
                state: TileState::Present,
                records: 5,
                bytes: 500,
                crc32: "12345678".into(),
                coverage: CoverageMask::FULL.to_hex(),
                source_timestamp: Some(1_779_999_000),
            },
        ],
    };

    let snap = PoiManifestSnapshot::from_manifest(manifest).unwrap();
    // Notice we intentionally do NOT populate `present_missing_tile` in MemoryPoiSource
    let source = MemoryPoiSource::from_snapshot(snap, BTreeMap::new());

    // 1. Query inside verified Empty tile -> Complete with 0 POIs and 0 tiles read
    let res_empty = execute_poi_query(
        &source,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [8.2, 50.2, 8.4, 50.4],
                route_points: None,
            },
            categories: vec![PoiCategory::Water],
            limit: None,
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_empty.coverage, PoiCoverage::Complete);
    assert_eq!(res_empty.pois.len(), 0);
    assert_eq!(res_empty.tiles_read, 0);

    // 2. Query inside missing Present tile -> MUST downgrade to Uncovered (never Complete!)
    let res_missing = execute_poi_query(
        &source,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [9.2, 50.2, 9.4, 50.4],
                route_points: None,
            },
            categories: vec![PoiCategory::Water],
            limit: None,
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_missing.coverage, PoiCoverage::Uncovered);
    assert_eq!(res_missing.covered_cells, 0);

    // 3. Query straddling verified Empty tile + missing Present tile -> Partial!
    let res_partial = execute_poi_query(
        &source,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [8.8, 50.2, 9.2, 50.4],
                route_points: None,
            },
            categories: vec![PoiCategory::Water],
            limit: None,
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_partial.coverage, PoiCoverage::Partial);
    assert!(res_partial.covered_cells > 0);
    assert!(res_partial.covered_cells < res_partial.required_cells);
}

#[test]
fn corridor_query_and_hybrid_merge_rank_and_deduplicate_properly() {
    let tile = TileCoord::new(8, 50).unwrap();
    let mut records = Vec::new();
    // Cluster 15 bike shops near start, 1 water tap near middle, 1 bakery near end
    for i in 0..15u64 {
        records.push(sample_record(
            1000 + i,
            8.50 + (i as f64) * 0.0001,
            50.10,
            PoiCategory::Bike,
            Some(&format!("City Bike {i}")),
        ));
    }
    records.push(sample_record(
        2001,
        8.50,
        50.50,
        PoiCategory::Water,
        Some("Rural Spring"),
    ));
    records.push(sample_record(
        3001,
        8.50,
        50.90,
        PoiCategory::FoodShop,
        Some("Finish Bakery"),
    ));

    let (bytes, hdr) = encode_bpoi_tile(&BpoiTileInput {
        tile,
        built_at: 1_780_000_000,
        source_timestamp: 1_779_999_000,
        coverage: CoverageMask::FULL,
        records,
        compress: true,
    })
    .unwrap();
    let decoded = Arc::new(decode_bpoi_tile(&bytes, true).unwrap());

    let manifest = PoiManifest {
        format_version: BPOI_FORMAT_VERSION,
        release: "20261223-corridor".into(),
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at: 1_780_000_000,
        source_timestamp: Some(1_779_999_000),
        supported_element_types: vec!["node".into(), "way".into(), "relation".into()],
        categories: PoiCategory::ALL.to_vec(),
        attribution: "© OpenStreetMap contributors".into(),
        sources: vec![],
        tiles: vec![PoiManifestTile {
            tile: tile.name(),
            state: TileState::Present,
            records: hdr.record_count,
            bytes: bytes.len() as u32,
            crc32: format!("{:08x}", hdr.crc32),
            coverage: CoverageMask::FULL.to_hex(),
            source_timestamp: Some(1_779_999_000),
        }],
    };
    let mut tile_map = BTreeMap::new();
    tile_map.insert(tile, decoded);
    let source = MemoryPoiSource::from_snapshot(
        PoiManifestSnapshot::from_manifest(manifest).unwrap(),
        tile_map,
    );

    // Query with tight limit=5: 20-bucket round-robin MUST include Rural Spring & Finish Bakery!
    let res = execute_poi_query(
        &source,
        &PoiQueryRequest {
            scope: PoiQueryScope::Corridor {
                points: vec![[8.50, 50.10, 0.0], [8.50, 50.90, 88_955.0]],
                radius_m: 500,
            },
            categories: vec![PoiCategory::Bike, PoiCategory::Water, PoiCategory::FoodShop],
            limit: Some(5),
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res.coverage, PoiCoverage::Complete);
    assert!(res.truncated);
    assert_eq!(res.pois.len(), 5);
    assert!(res.pois.iter().any(|p| p.name == "Rural Spring"));
    assert!(res.pois.iter().any(|p| p.name == "Finish Bakery"));

    // Hybrid merge prefers fresher live record on duplicate OsmId
    let local = vec![res.pois[0].clone()];
    let mut fresher = res.pois[0].clone();
    fresher.name = "Updated Live Name".into();
    let (merged, _) = merge_hybrid_pois(local, vec![fresher], None, None, 300);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].name, "Updated Live Name");
}

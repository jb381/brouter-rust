use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_map_creator::{
    PoiExtractConfig, ReleasePublishConfig, build_poi_release, extract_pois_from_pbf,
};
use brouter_pois::{
    CoveragePolygon, MapBounds, PoiCoverage, PoiManifestSnapshot, PoiQueryLimits, PoiQueryRequest,
    PoiQueryScope, decode_bpoi_tile, execute_poi_query,
};

#[test]
fn extracts_and_publishes_real_dreieich_pbf_end_to_end() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_poi_extract_{nonce}"));
    let out_dir = tmp.join("pois");
    let work_dir = tmp.join("work");

    let dreieich_bounds = MapBounds {
        west: 8.65,
        south: 49.95,
        east: 8.78,
        north: 50.05,
    };
    let poly = CoveragePolygon::from_bbox("dreieich", dreieich_bounds).unwrap();

    let shard = extract_pois_from_pbf(&PoiExtractConfig {
        pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
        source_id: "dreieich".into(),
        source_url: None,
        source_sha256: None,
        source_md5: None,
        coverage_polygons: vec![poly],
        work_dir: Some(work_dir),
        include_relations: true,
        fallback_source_timestamp: Some(1_780_000_000),
    })
    .expect("extract_pois_from_pbf failed");

    assert!(shard.stats.nodes_scanned > 0);
    assert!(shard.stats.ways_scanned > 0);

    let mut pub_cfg = ReleasePublishConfig::new(&out_dir);
    pub_cfg.release_id = Some("20261223-dreieich".into());
    pub_cfg.built_at = Some(1_780_000_500);
    let rel = build_poi_release(&[shard], &pub_cfg).expect("build_poi_release failed");

    assert!(rel.manifest_path.is_file());
    assert!(rel.current_pointer_path.as_ref().unwrap().is_file());
    assert!(rel.present_tiles + rel.empty_tiles > 0);

    // Verify every present tile decodes deeply and validates against manifest
    let snap = PoiManifestSnapshot::from_manifest(rel.manifest.clone()).unwrap();
    let mut tile_map = std::collections::BTreeMap::new();
    for (coord, (entry, _)) in &snap.tiles {
        if entry.state == brouter_pois::TileState::Present {
            let p = rel
                .release_dir
                .join("tiles")
                .join(format!("{}.bpoi", coord.name()));
            let raw = fs::read(&p).unwrap();
            let decoded = decode_bpoi_tile(&raw, true).unwrap();
            assert_eq!(decoded.header.record_count, entry.records);
            assert_eq!(format!("{:08x}", decoded.header.crc32), entry.crc32);
            tile_map.insert(*coord, std::sync::Arc::new(decoded));
        }
    }

    // Query inside the interior of dreieich_bounds -> MUST be Complete coverage
    let mem = brouter_pois::MemoryPoiSource::from_snapshot(snap, tile_map);
    let res = execute_poi_query(
        &mem,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [8.69, 49.99, 8.74, 50.02],
                route_points: None,
            },
            categories: brouter_pois::PoiCategory::ALL.to_vec(),
            limit: Some(100),
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res.coverage, PoiCoverage::Complete);

    // Query outside dreieich_bounds -> MUST be Uncovered
    let res_out = execute_poi_query(
        &mem,
        &PoiQueryRequest {
            scope: PoiQueryScope::Bbox {
                bounds: [13.30, 52.45, 13.50, 52.55],
                route_points: None,
            },
            categories: brouter_pois::PoiCategory::ALL.to_vec(),
            limit: Some(100),
        },
        &PoiQueryLimits::default(),
    )
    .unwrap();
    assert_eq!(res_out.coverage, PoiCoverage::Uncovered);

    // Re-publishing with the same immutable release ID must fail
    let dup_shard = extract_pois_from_pbf(&PoiExtractConfig {
        pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
        source_id: "dreieich".into(),
        source_url: None,
        source_sha256: None,
        source_md5: None,
        coverage_polygons: vec![],
        work_dir: None,
        include_relations: false,
        fallback_source_timestamp: Some(1_780_000_000),
    })
    .unwrap();
    assert!(!dup_shard.include_relations);
    assert!(build_poi_release(&[dup_shard], &pub_cfg).is_err());

    // Empty/zero-byte PBF input must be rejected (never turned into verified empty coverage)
    let empty_pbf = tmp.join("empty.pbf");
    fs::write(&empty_pbf, b"").unwrap();
    assert!(
        extract_pois_from_pbf(&PoiExtractConfig {
            pbf_path: empty_pbf,
            source_id: "empty".into(),
            source_url: None,
            source_sha256: None,
            source_md5: None,
            coverage_polygons: vec![CoveragePolygon::from_bbox("dreieich", dreieich_bounds).unwrap()],
            work_dir: None,
            include_relations: true,
            fallback_source_timestamp: None,
        })
        .is_err()
    );

    let _ = fs::remove_dir_all(&tmp);
}

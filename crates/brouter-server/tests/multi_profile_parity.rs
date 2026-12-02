//! Multi-profile routing regression & parity tests, multi-point GetInfo/GetElev,
//! and RFC 8259 GeoJSON escaping checks.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_core::{
    EngineMode, OutputFormat, Poi, RoutingEngine, RoutingRequest, TurnInstructionMode,
    WaypointInput,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_util::RawCoord;

#[test]
fn multi_profile_dreieich_parity_and_multipoint_info() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_parity_{nonce}"));
    let seg_dir = tmp.join("segments");

    build_segments(&MapCreatorConfig {
        pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
        lookups_path: PathBuf::from("../../fixtures/profiles2/lookups.dat"),
        filter_profile_path: PathBuf::from("../../fixtures/profiles2/all.brf"),
        report_profile_path: Some(PathBuf::from("../../fixtures/profiles2/trekking.brf")),
        check_profile_path: Some(PathBuf::from("../../fixtures/profiles2/softaccess.brf")),
        elevation_dir: Some(PathBuf::from("../../fixtures/map-creator")),
        elevation_fallback_dir: None,
        output_dir: seg_dir.clone(),
        skip_encoding_check: true,
    })
    .expect("build_segments");

    let lookups = Arc::new(
        LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
    );
    let source = Arc::new(FileSegmentSource::new(&seg_dir)) as Arc<dyn SegmentSource>;
    let uncached_source =
        Arc::new(FileSegmentSource::new(&seg_dir).with_tile_cache_bytes(0)) as Arc<dyn SegmentSource>;
    let empty = HashMap::new();

    // 1. Multi-profile deterministic routing across bike, gravel, mtb, car, and shortest
    for profile_name in [
        "trekking",
        "fastbike",
        "gravel",
        "mtb",
        "car-vario",
        "shortest",
    ] {
        let profile = Arc::new(
            CompiledProfile::from_file(
                format!("../../fixtures/profiles2/{profile_name}.brf"),
                Arc::clone(&lookups),
                &empty,
            )
            .expect(profile_name),
        );
        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
            WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
        ]);
        req.format = OutputFormat::GeoJson;
        req.turn_instruction_mode = Some(TurnInstructionMode::from_code(3));
        req.pois = vec![Poi {
            name: "O'Brien's Café\tStop".to_owned(),
            coord: RawCoord::from_lon_lat(8.7215, 50.0005),
            selev: i16::MIN,
        }];

        let engine = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile));
        let out1 = engine.route(&req).expect(profile_name);
        let track1 = out1.track.as_ref().expect("track");
        assert!(
            track1.distance >= 500 && track1.distance <= 3000,
            "{profile_name} unexpected distance {}",
            track1.distance
        );

        // Verify valid RFC 8259 JSON even with apostrophes, tabs, and Unicode in POI names
        let parsed: serde_json::Value = serde_json::from_str(&out1.formatted)
            .unwrap_or_else(|e| panic!("{profile_name} emitted invalid GeoJSON: {e}"));
        assert_eq!(parsed["type"], "FeatureCollection");

        // Compare warm micro-tile LRU run against an independent uncached source
        let warm = RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile))
            .route(&req)
            .expect(profile_name);
        let uncached = RoutingEngine::new(Arc::clone(&uncached_source), Arc::clone(&profile))
            .route(&req)
            .expect(profile_name);
        let track_warm = warm.track.as_ref().expect("warm track");
        let track_uncached = uncached.track.as_ref().expect("uncached track");
        assert_eq!(track1.distance, track_warm.distance);
        assert_eq!(track1.cost, track_warm.cost);
        assert_eq!(track1.ascend, track_warm.ascend);
        assert_eq!(track1.distance, track_uncached.distance);
        assert_eq!(track1.cost, track_uncached.cost);
        assert_eq!(track1.ascend, track_uncached.ascend);
    }

    // 2. Multi-point GetInfo & GetElev
    let trekking = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            Arc::clone(&lookups),
            &empty,
        )
        .unwrap(),
    );
    let mut info_req = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("p1", 8.720897, 50.002515),
        WaypointInput::from_lon_lat("p2", 8.723658, 49.997510),
    ]);
    info_req.engine_mode = EngineMode::GetInfo;
    info_req.format = OutputFormat::GeoJson;
    let info_out = RoutingEngine::new(Arc::clone(&source), Arc::clone(&trekking))
        .route(&info_req)
        .expect("multi-point GetInfo");
    let info_json: serde_json::Value =
        serde_json::from_str(&info_out.formatted).expect("valid multi-point GetInfo JSON");
    let info_features = info_json["features"].as_array().unwrap();
    assert_eq!(info_features.len(), 2);
    assert!(info_features[0]["properties"]["message"].is_string());
    assert!(info_features[1]["properties"]["message"].is_string());

    let mut elev_req = info_req;
    elev_req.engine_mode = EngineMode::GetElev;
    let elev_out = RoutingEngine::new(Arc::clone(&source), Arc::clone(&trekking))
        .route(&elev_req)
        .expect("multi-point GetElev");
    let elev_json: serde_json::Value =
        serde_json::from_str(&elev_out.formatted).expect("valid multi-point GetElev JSON");
    let elev_features = elev_json["features"].as_array().unwrap();
    assert_eq!(elev_features.len(), 2);
    assert_eq!(info_features[0]["geometry"], elev_features[0]["geometry"]);
    assert_eq!(info_features[1]["geometry"], elev_features[1]["geometry"]);
    assert!(elev_features[0]["properties"]["message"].is_null());
    assert!(elev_features[1]["properties"]["message"].is_null());

    let _ = fs::remove_dir_all(&tmp);
}

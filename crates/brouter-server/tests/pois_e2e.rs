mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use brouter_map_creator::{
    PoiExtractConfig, ReleasePublishConfig, build_poi_release, extract_pois_from_pbf,
};
use brouter_mapaccess::FileSegmentSource;
use brouter_pois::{
    CoveragePolygon, MapBounds, PoiCategory, PoiCoverage, PoiQueryRequest, PoiQueryResponse,
    PoiQueryScope, PoiStatusResponse,
};
use brouter_server::pois::{FilePoiStore, PoiService, check_poi_dataset, sync::download_poi_release};
use brouter_server::{AppState, build_router};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use tower_http::services::ServeDir;

#[tokio::test]
async fn poi_http_api_check_and_mirror_download_end_to_end() {
    let tmp = common::temp_dir("brouter_pois_e2e");
    let seg_dir = tmp.path().join("segments");
    let poi_dir = tmp.path().join("pois");
    let work_dir = tmp.path().join("work");
    let mirror_dl_dir = tmp.path().join("downloaded_pois");
    fs::create_dir_all(&seg_dir).unwrap();

    // 1. Build a real .bpoi release from the Dreieich PBF fixture
    let coverage_bounds = MapBounds {
        west: 8.65,
        south: 49.95,
        east: 8.78,
        north: 50.05,
    };
    let shard = extract_pois_from_pbf(&PoiExtractConfig {
        pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
        source_id: "dreieich".into(),
        source_url: None,
        source_sha256: None,
        source_md5: None,
        coverage_polygons: vec![CoveragePolygon::from_bbox("dreieich", coverage_bounds).unwrap()],
        work_dir: Some(work_dir),
        include_relations: true,
        fallback_source_timestamp: Some(1_780_000_000),
    })
    .unwrap();
    let mut pub_cfg = ReleasePublishConfig::new(&poi_dir);
    pub_cfg.release_id = Some("20261223-e2e".into());
    pub_cfg.built_at = Some(1_780_000_123);
    let published = build_poi_release(&[shard], &pub_cfg).unwrap();
    assert_eq!(published.release_id, "20261223-e2e");

    // 2. Verify dataset check (both fast container and --deep modes)
    let fast_chk = check_poi_dataset(&poi_dir, false).unwrap();
    assert_eq!(fast_chk.release, "20261223-e2e");
    let deep_chk = check_poi_dataset(&poi_dir, true).unwrap();
    assert_eq!(deep_chk.total_records, fast_chk.total_records);

    // 3. Spin up Axum router with PoiService attached
    let store = Arc::new(FilePoiStore::open(&poi_dir, 16 * 1024 * 1024));
    let poi_svc = Arc::new(PoiService::from_file_store(store));
    let profiles = common::new_profile_store(None);
    let app = build_router(AppState {
        segments: Arc::new(FileSegmentSource::new(&seg_dir)),
        profiles,
        concurrency: Arc::new(Semaphore::new(2)),
        max_running_time: Duration::from_secs(30),
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: None,
        pois: Some(poi_svc),
    });

    // 4. GET /api/pois/status
    let resp = app
        .clone()
        .oneshot(Request::get("/api/pois/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let status: PoiStatusResponse = serde_json::from_slice(&body).unwrap();
    assert!(status.enabled);
    assert!(status.available);
    assert_eq!(status.release.as_deref(), Some("20261223-e2e"));
    assert_eq!(status.source_timestamp, Some(1_780_000_000));

    // 5. POST /api/pois/query — Complete inside coverage bounds
    let req_complete = PoiQueryRequest {
        scope: PoiQueryScope::Bbox {
            bounds: [8.69, 49.99, 8.74, 50.02],
            route_points: None,
        },
        categories: PoiCategory::ALL.to_vec(),
        limit: Some(100),
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/pois/query")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_complete).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed: PoiQueryResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.coverage, PoiCoverage::Complete);
    assert_eq!(parsed.release.as_deref(), Some("20261223-e2e"));

    // 6. POST /api/pois/query — Partial when straddling coverage edge
    let req_partial = PoiQueryRequest {
        scope: PoiQueryScope::Bbox {
            bounds: [8.70, 49.99, 8.90, 50.02],
            route_points: None,
        },
        categories: PoiCategory::ALL.to_vec(),
        limit: Some(100),
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/pois/query")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_partial).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed_partial: PoiQueryResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed_partial.coverage, PoiCoverage::Partial);

    // 7. POST /api/pois/query — Over-limit bbox returns 422 Unprocessable Entity
    let req_huge = PoiQueryRequest {
        scope: PoiQueryScope::Bbox {
            bounds: [5.0, 45.0, 15.0, 55.0],
            route_points: None,
        },
        categories: vec![PoiCategory::Bike],
        limit: None,
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/pois/query")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_huge).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 8. Mirror download (`brouter pois download`) over live local HTTP server
    let mirror_app = Router::new().fallback_service(ServeDir::new(poi_dir.join("v1")));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mirror_task = tokio::spawn(async move {
        let _ = axum::serve(listener, mirror_app).await;
    });

    let base_url = format!("http://{addr}");
    let summary = download_poi_release(&base_url, &mirror_dl_dir, None, false)
        .await
        .expect("mirror download failed");
    assert_eq!(summary.release, "20261223-e2e");
    assert_eq!(summary.tiles_downloaded, published.present_tiles);
    assert_eq!(summary.empty_tiles_recorded, published.empty_tiles);
    // Downloaded dataset passes deep check cleanly
    let dl_chk = check_poi_dataset(&mirror_dl_dir, true).unwrap();
    assert_eq!(dl_chk.total_records, published.total_records);

    // A valid container under the wrong name still has a valid CRC and count.
    // Reject it before publishing the local release, in both check modes and on download.
    let release = poi_dir.join("v1/releases/20261223-e2e");
    let path = release.join("manifest.json");
    let mut manifest: brouter_pois::PoiManifest = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let entry = manifest.tiles.iter_mut().find(|t| t.records > 0).unwrap();
    let wrong = brouter_pois::TileCoord::new(9, 50).unwrap().name();
    fs::rename(
        release.join(format!("tiles/{}.bpoi", entry.tile)),
        release.join(format!("tiles/{wrong}.bpoi")),
    ).unwrap();
    entry.tile = wrong;
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    for deep in [false, true] {
        let err = check_poi_dataset(&poi_dir, deep).unwrap_err();
        assert!(err.to_string().contains("coordinates do not match"));
    }
    let invalid_dir = tmp.path().join("invalid");
    let err = download_poi_release(&base_url, &invalid_dir, None, false).await.unwrap_err();
    assert!(err.contains("does not match manifest"), "{err}");
    assert!(!invalid_dir.join("v1/current.json").exists());

    mirror_task.abort();
}

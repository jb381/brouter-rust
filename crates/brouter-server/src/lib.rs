//! BRouter HTTP server (Axum) and CLI library.

pub mod cli;
pub mod docs;
pub mod download;
pub mod http;
pub mod params;
pub mod profiles;

pub use http::{AppState, McpHttpConfig, build_router};
pub use profiles::{ProfileStore, ProfileSummary};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use brouter_map_creator::{MapCreatorConfig, build_segments};
    use brouter_mapaccess::FileSegmentSource;
    use tokio::sync::Semaphore;
    use tower::ServiceExt;

    use crate::http::{AppState, McpHttpConfig, build_router};
    use crate::profiles::ProfileStore;

    #[tokio::test]
    async fn server_endpoints_end_to_end() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_server_test_{nonce}"));
        let seg_dir = tmp.join("segments");
        let custom_dir = tmp.join("custom");

        // Build real Dreieich .rd5 segments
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
        .expect("build_segments failed");

        let profiles = Arc::new(
            ProfileStore::new(
                &PathBuf::from("../../fixtures/profiles2/lookups.dat"),
                PathBuf::from("../../fixtures/profiles2"),
                Some(custom_dir),
                None,
            )
            .unwrap(),
        );

        let app = build_router(AppState {
            segments: Arc::new(FileSegmentSource::new(&seg_dir)),
            profiles,
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(30),
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: Some(McpHttpConfig::default()),
        });

        // 1. GET /api/profiles
        let resp = app
            .clone()
            .oneshot(Request::get("/api/profiles").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(list.as_array().unwrap().len() >= 10);

        // 2. GET /api/segments
        let resp = app
            .clone()
            .oneshot(Request::get("/api/segments").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let segs: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(segs.as_array().unwrap().len(), 2);

        // 2b. GET /api/version
        let resp = app
            .clone()
            .oneshot(Request::get("/api/version").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let ver: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(ver["name"], "brouter-server");
        assert!(ver["version"].as_str().is_some_and(|v| !v.is_empty()));

        // 3. GET /brouter (GeoJSON route across Dreieich segment border)
        let resp = app
            .clone()
            .oneshot(
                Request::get(
                    "/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&alternativeidx=0&format=geojson&timode=3",
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let geojson: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(geojson["type"], "FeatureCollection");
        let coords = geojson["features"][0]["geometry"]["coordinates"]
            .as_array()
            .unwrap();
        assert_eq!(coords.len(), 51);

        // 4. POST /brouter (form-urlencoded with profile override)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/brouter")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "lonlats=8.723037,50.000491|8.712737,50.002899&profile=trekking&format=gpx&profile:avoid_unsafe=1.0",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let gpx = String::from_utf8(body.to_vec()).unwrap();
        assert!(gpx.contains("<gpx"));
        assert!(gpx.contains("<trkpt"));

        // 5. POST /brouter/profile (upload custom profile & route with it)
        let trekking_src = fs::read_to_string("../../fixtures/profiles2/trekking.brf").unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/brouter/profile")
                    .body(Body::from(trekking_src))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let upload_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let custom_id = upload_json["profileid"].as_str().unwrap();
        assert!(custom_id.starts_with("custom_"));

        let resp = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile={custom_id}&format=csv"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 6. Invalid profile upload returns JSON error
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/brouter/profile")
                    .body(Body::from("---context:way\nassign costfactor divide 1 0\n"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(err_json["error"].as_str().is_some());

        // 7. GET /api/openapi.yaml
        let resp = app
            .clone()
            .oneshot(Request::get("/api/openapi.yaml").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("application/yaml"));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let yaml = String::from_utf8(body.to_vec()).unwrap();
        assert!(yaml.contains("openapi: 3.1.0"));
        assert!(yaml.contains("/brouter:"));
        assert!(yaml.contains("/api/segments:"));

        // 8. GET /api/docs
        let resp = app
            .clone()
            .oneshot(Request::get("/api/docs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/html"));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("/api/openapi.yaml"));
        assert!(html.contains("BRouter Rust"));

        // 9. Streamable HTTP POST /mcp rejects untrusted Origin even with valid Host (P1 security check)
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        });
        let evil_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header("host", "127.0.0.1:17777")
                    .header("origin", "https://evil.example")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(init_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(evil_resp.status(), StatusCode::FORBIDDEN);
        assert!(evil_resp.headers().get("access-control-allow-origin").is_none());

        // 10. Streamable HTTP POST /mcp accepts trusted loopback Origin and returns Mcp-Session-Id
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header("host", "127.0.0.1:17777")
                    .header("origin", "http://127.0.0.1:17777")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(init_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .expect("Mcp-Session-Id header returned")
            .to_owned();
        assert!(!session_id.is_empty());

        // 11. Bearer token guard rejects unauthenticated requests when configured
        let auth_app = build_router(AppState {
            segments: Arc::new(FileSegmentSource::new(&seg_dir)),
            profiles: Arc::new(
                ProfileStore::new(
                    &PathBuf::from("../../fixtures/profiles2/lookups.dat"),
                    PathBuf::from("../../fixtures/profiles2"),
                    None,
                    None,
                )
                .unwrap(),
            ),
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(30),
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: Some(McpHttpConfig {
                bearer_token: Some("secret-token-123".to_owned()),
                ..McpHttpConfig::default()
            }),
        });
        let unauth = auth_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header("host", "127.0.0.1:17777")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(init_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        let authed = auth_app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header("host", "127.0.0.1:17777")
                    .header("authorization", "Bearer secret-token-123")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(init_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);

        // 12. Path traversal rejection
        let resp = app
            .oneshot(
                Request::get("/api/profiles/..%2F..%2Fetc%2Fpasswd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_client_error());

        let _ = fs::remove_dir_all(&tmp);
    }
}

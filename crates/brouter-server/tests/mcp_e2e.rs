//! End-to-end MCP client <-> server protocol integration tests over an in-memory duplex transport.

mod common;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_mcp::{BrouterMcpServer, McpConfig};
use brouter_server::http::OPENAPI_YAML;
use brouter_service::ProfileRepository;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ReadResourceRequestParams, ResourceContents};
use serde_json::json;

async fn call_tool(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &'static str,
    args: Option<serde_json::Value>,
) -> CallToolResult {
    let mut params = CallToolRequestParams::new(name);
    if let Some(v) = args {
        params = params.with_arguments(v.as_object().unwrap().clone());
    }
    client.call_tool(params).await.expect(name)
}

async fn call_tool_ok(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &'static str,
    args: Option<serde_json::Value>,
) -> serde_json::Value {
    let res = call_tool(client, name, args).await;
    assert_ne!(
        res.is_error,
        Some(true),
        "tool `{name}` returned error: {res:?}"
    );
    res.structured_content
        .unwrap_or_else(|| panic!("tool `{name}` missing structured_content"))
}

async fn post_mcp(
    client: &reqwest::Client,
    url: &str,
    host: &str,
    token: Option<&str>,
    body: &serde_json::Value,
) -> reqwest::Response {
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("Host", host);
    if let Some(tok) = token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    req.json(body).send().await.unwrap()
}

#[tokio::test]
async fn mcp_protocol_tools_and_resources_end_to_end() {
    let tmp = common::temp_dir("brouter_mcp_e2e");
    let seg_dir = tmp.path().join("segments");
    let custom_dir = tmp.path().join("custom");
    let export_dir = tmp.path().join("exports");
    fs::create_dir_all(&export_dir).unwrap();

    // Start a tiny local mock Photon server so `geocode` is tested deterministically offline
    let photon_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let photon_hits_srv = Arc::clone(&photon_hits);
    let mock_photon_app = axum::Router::new().route(
        "/api",
        axum::routing::get(move || {
            let hits = Arc::clone(&photon_hits_srv);
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(json!({
                    "type": "FeatureCollection",
                    "features": [{
                        "type": "Feature",
                        "geometry": { "type": "Point", "coordinates": [8.720897, 50.002515] },
                        "properties": {
                            "name": "Dreieich-Sprendlingen",
                            "district": "Sprendlingen",
                            "postcode": "63303",
                            "city": "Dreieich",
                            "state": "Hesse",
                            "country": "Germany",
                            "osm_type": "N",
                            "osm_key": "place",
                            "osm_value": "suburb",
                            "extent": [8.70, 50.02, 8.75, 49.99]
                        }
                    }]
                }))
            }
        }),
    );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_photon_app).await;
    });

    // Compile real Dreieich .rd5 test segments
    common::build_dreieich_segments(&seg_dir);
    let profiles = common::new_profile_store(Some(custom_dir)) as Arc<dyn ProfileRepository>;
    let segments = Arc::new(FileSegmentSource::new(&seg_dir)) as Arc<dyn SegmentSource>;

    let server = BrouterMcpServer::new(
        segments,
        profiles,
        McpConfig {
            max_concurrency: 2,
            express_permits: 1,
            timeout: Duration::from_secs(30),
            route_cache_bytes: 64 * 1024 * 1024,
            ui_base_url: Some("http://127.0.0.1:17777".to_owned()),
            openapi_yaml: Some(OPENAPI_YAML.to_owned()),
            export_dir: Some(export_dir.clone()),
            offline: false,
            geocode_base_url: Some(format!("http://{mock_addr}/api")),
            allow_nominatim_fallback: false,
        },
    );

    // Wire real rmcp client <-> server over tokio::io::duplex
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server serve");
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.expect("client connect");

    // 1. Verify advertised tools
    let tools = client.list_tools(None).await.expect("list_tools");
    let tool_names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "list_profiles",
        "get_profile_source",
        "list_segments",
        "plan_route",
        "plan_roundtrip",
        "get_point_info",
        "validate_profile",
        "geocode",
        "export_route_gpx",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing expected tool `{expected}` in {tool_names:?}"
        );
    }

    // 2. Verify advertised resources & read them
    let resources = client.list_resources(None).await.expect("list_resources");
    let uris: Vec<&str> = resources.resources.iter().map(|r| r.uri.as_str()).collect();
    assert!(uris.contains(&"brouter://profiles"));
    assert!(uris.contains(&"brouter://segments"));
    assert!(uris.contains(&"brouter://openapi"));

    let openapi_res = client
        .read_resource(ReadResourceRequestParams::new("brouter://openapi"))
        .await
        .expect("read brouter://openapi");
    match &openapi_res.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert!(text.contains("openapi: 3.1.0"));
        }
        other => panic!("expected text resource, got {other:?}"),
    }

    let templates = client
        .list_resource_templates(None)
        .await
        .expect("list_resource_templates");
    assert!(
        templates
            .resource_templates
            .iter()
            .any(|t| t.uri_template == "brouter://profiles/{name}")
    );
    let profile_res = client
        .read_resource(ReadResourceRequestParams::new("brouter://profiles/trekking"))
        .await
        .expect("read brouter://profiles/trekking");
    match &profile_res.contents[0] {
        ResourceContents::TextResourceContents {
            mime_type, text, ..
        } => {
            assert_eq!(mime_type.as_deref(), Some("text/plain"));
            assert!(text.contains("---context:global"));
        }
        other => panic!("expected text resource, got {other:?}"),
    }
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new("brouter://profiles/no-such-profile"))
            .await
            .is_err()
    );

    for bad_uri in ["brouter://profiles/../x", "brouter://profiles/..%2Fx"] {
        let err = client
            .read_resource(ReadResourceRequestParams::new(bad_uri))
            .await
            .expect_err("invalid profile name must fail");
        assert!(
            format!("{err:?}").contains("-32602"),
            "expected invalid_params (-32602) for {bad_uri}, got: {err:?}"
        );
    }

    // 2b. Call geocode BEFORE list_segments (cold cache) and verify in_installed_segments is populated
    let sc_cold = call_tool_ok(
        &client,
        "geocode",
        Some(json!({ "query": "Dreieich", "limit": 3, "bias_lon": 8.72, "bias_lat": 50.00 })),
    )
    .await;
    assert_eq!(sc_cold["provider"], "photon");
    assert_eq!(sc_cold["results"][0]["district"], "Sprendlingen");
    assert_eq!(sc_cold["results"][0]["postcode"], "63303");
    assert_eq!(sc_cold["results"][0]["in_installed_segments"], true);
    assert!(sc_cold["results"][0]["distance_from_bias_km"].as_f64().unwrap() < 1.0);
    assert_eq!(sc_cold["results"][0]["bbox"]["min_lat"], 49.99);
    assert_eq!(sc_cold["results"][0]["bbox"]["max_lat"], 50.02);
    assert_eq!(photon_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 3. Call list_profiles (filtered to bikes)
    let sc = call_tool_ok(&client, "list_profiles", Some(json!({"mode": "bike"}))).await;
    assert!(sc["count"].as_u64().unwrap() >= 4);

    // 4. Call list_segments
    let sc = call_tool_ok(&client, "list_segments", None).await;
    assert_eq!(sc["count"], 2);

    // 5. Call plan_route across Dreieich segment boundary covering (include_gpx, include_geojson) matrix
    let sc = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515, "name": "Start"},
                {"lon": 8.723658, "lat": 49.997510, "name": "End"}
            ],
            "profile": "trekking",
            "include_gpx": true
        })),
    )
    .await;
    assert!(sc["distance_m"].as_i64().unwrap() > 500);
    assert!(sc["climb_count"].is_u64());
    assert!(sc["max_waypoint_snap_m"].as_f64().is_some());
    assert!(sc["ui_permalink"].as_str().unwrap().starts_with("http://127.0.0.1:17777/#map="));
    assert!(sc["gpx"].as_str().unwrap().contains("<gpx"));
    assert!(sc["geojson"].is_null());

    // GeoJSON-only & combined GPX+GeoJSON
    let sc_gj = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "profile": "trekking",
            "include_geojson": true
        })),
    )
    .await;
    assert!(sc_gj["gpx"].is_null());
    let gj_val: serde_json::Value =
        serde_json::from_str(sc_gj["geojson"].as_str().unwrap()).unwrap();
    assert_eq!(gj_val["type"], "FeatureCollection");

    let sc_both = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "profile": "trekking",
            "include_gpx": true,
            "include_geojson": true
        })),
    )
    .await;
    assert!(sc_both["gpx"].as_str().unwrap().contains("<gpx"));
    assert!(sc_both["geojson"].as_str().unwrap().contains("FeatureCollection"));

    // 6. Call get_point_info
    let sc = call_tool_ok(
        &client,
        "get_point_info",
        Some(json!({
            "points": [{"lon": 8.720897, "lat": 50.002515}],
            "profile": "trekking"
        })),
    )
    .await;
    let first = &sc["results"][0];
    assert!(first["error"].is_null());
    assert!(first["elevation_m"].as_f64().is_some());
    assert!(first["snap_distance_m"].as_f64().is_some());

    // 7. Call plan_roundtrip and verify its ui_permalink contains >= 2 loop waypoints
    let sc = call_tool_ok(
        &client,
        "plan_roundtrip",
        Some(json!({
            "start": {"lon": 8.720897, "lat": 50.002515},
            "radius_km": 0.4,
            "loop_points": 3,
            "profile": "trekking"
        })),
    )
    .await;
    assert!(sc["distance_m"].as_i64().unwrap() > 100);
    let rt_link = sc["ui_permalink"]
        .as_str()
        .expect("roundtrip ui_permalink should be populated from loop waypoints");
    let lonlats_part = rt_link
        .split("lonlats=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    assert!(
        lonlats_part.split(';').count() >= 2,
        "roundtrip permalink must contain >= 2 waypoints to reopen in UI, got: {rt_link}"
    );

    // 8. Call validate_profile (save=true) and then route with saved custom profile
    let trekking_src = fs::read_to_string(common::profiles_dir().join("trekking.brf")).unwrap();
    let sc = call_tool_ok(
        &client,
        "validate_profile",
        Some(json!({ "source": trekking_src, "save": true })),
    )
    .await;
    let saved_id = sc["saved_profile_id"].as_str().unwrap().to_owned();
    assert!(saved_id.starts_with("custom_"));

    let sc = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "profile": saved_id
        })),
    )
    .await;
    assert!(sc["distance_m"].as_i64().unwrap() > 500);

    // 9. Invalid profile produces a tool-level error (`is_error = true`), not a protocol crash
    let res = call_tool(
        &client,
        "validate_profile",
        Some(json!({
            "source": "---context:way\nassign costfactor divide 1 0\n",
            "save": false
        })),
    )
    .await;
    assert_eq!(res.is_error, Some(true));

    // 10. Normalized geocode call hits TTL cache without another HTTP request
    let sc_cached = call_tool_ok(
        &client,
        "geocode",
        Some(json!({ "query": "  dreieich  ", "limit": 3, "bias_lon": 8.72, "bias_lat": 50.00 })),
    )
    .await;
    assert_eq!(sc_cached["provider"], "photon");
    assert_eq!(sc_cached["query"], "dreieich");
    assert_eq!(sc_cached["results"].as_array().unwrap().len(), 1);
    assert_eq!(sc_cached["results"][0]["in_installed_segments"], true);
    assert_eq!(
        photon_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "second normalized geocode call should hit cache without another HTTP request"
    );

    // 10a. get_profile_source on unknown profile returns list_profiles hint
    let bad_src = call_tool(
        &client,
        "get_profile_source",
        Some(json!({ "name": "no-such-profile" })),
    )
    .await;
    assert_eq!(bad_src.is_error, Some(true));
    assert!(format!("{bad_src:?}").contains("list_profiles"));

    // 10b. Unknown profile & unmapped waypoint return actionable self-correction hints
    let bad_prof = call_tool(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "profile": "no-such-profile"
        })),
    )
    .await;
    assert_eq!(bad_prof.is_error, Some(true));
    assert!(format!("{bad_prof:?}").contains("list_profiles"));

    let unmapped = call_tool(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 0.0, "lat": 0.0},
                {"lon": 0.1, "lat": 0.1}
            ],
            "profile": "trekking"
        })),
    )
    .await;
    assert_eq!(unmapped.is_error, Some(true));
    assert!(
        format!("{unmapped:?}").contains("list_segments"),
        "expected list_segments hint, got: {unmapped:?}"
    );

    let in_nogo = call_tool(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "nogos": [{"lon": 8.723658, "lat": 49.997510, "radius_m": 50.0}],
            "profile": "trekking"
        })),
    )
    .await;
    assert_eq!(in_nogo.is_error, Some(true));
    assert!(
        format!("{in_nogo:?}").contains("nogo_polygons"),
        "expected nogo hint, got: {in_nogo:?}"
    );

    // 10c. Dropped middle via point inside a hard no-go must NOT skew max_waypoint_snap_m
    let sc_dropped_via = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.721850, "lat": 50.000500},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "nogos": [{"lon": 8.721850, "lat": 50.000500, "radius_m": 40.0}],
            "profile": "trekking"
        })),
    )
    .await;
    let dropped_snap = sc_dropped_via["max_waypoint_snap_m"].as_f64().unwrap();
    assert!(
        dropped_snap < 50.0,
        "expected accurate start/end snap (< 50 m) despite dropped via, got {dropped_snap}"
    );

    // 11. Call plan_route with a nogo_polygon
    let sc = call_tool_ok(
        &client,
        "plan_route",
        Some(json!({
            "waypoints": [
                {"lon": 8.720897, "lat": 50.002515},
                {"lon": 8.723658, "lat": 49.997510}
            ],
            "nogo_polygons": [{
                "points": [
                    {"lon": 8.7215, "lat": 50.0002},
                    {"lon": 8.7222, "lat": 50.0002},
                    {"lon": 8.7222, "lat": 50.0008},
                    {"lon": 8.7215, "lat": 50.0008}
                ],
                "weight": 5000.0
            }],
            "profile": "trekking"
        })),
    )
    .await;
    assert!(sc["distance_m"].as_i64().unwrap() > 500);
    assert!(sc["ui_permalink"].is_null());

    // 12. Call export_route_gpx: writes cleanly, blocks overwrite by default, allows overwrite=true, rejects traversal
    let dreieich_wpts = json!([
        {"lon": 8.720897, "lat": 50.002515},
        {"lon": 8.723658, "lat": 49.997510}
    ]);
    let sc = call_tool_ok(
        &client,
        "export_route_gpx",
        Some(json!({
            "waypoints": dreieich_wpts,
            "filename": "dreieich-test.gpx",
            "profile": "trekking",
            "track_name": "Dreieich Test"
        })),
    )
    .await;
    assert_eq!(sc["filename"], "dreieich-test.gpx");
    assert!(sc["bytes_written"].as_u64().unwrap() > 200);
    let written = fs::read_to_string(export_dir.join("dreieich-test.gpx")).unwrap();
    assert!(written.contains("<gpx"));
    assert!(written.contains("<trkpt"));

    // Second call with overwrite=false must fail
    let res = call_tool(
        &client,
        "export_route_gpx",
        Some(json!({
            "waypoints": dreieich_wpts,
            "filename": "dreieich-test.gpx",
            "overwrite": false
        })),
    )
    .await;
    assert_eq!(res.is_error, Some(true));

    // Overwrite=true succeeds
    let _ = call_tool_ok(
        &client,
        "export_route_gpx",
        Some(json!({
            "waypoints": dreieich_wpts,
            "filename": "dreieich-test.gpx",
            "overwrite": true
        })),
    )
    .await;

    // Path traversal rejected
    let res = call_tool(
        &client,
        "export_route_gpx",
        Some(json!({
            "waypoints": dreieich_wpts,
            "filename": "../escape.gpx"
        })),
    )
    .await;
    assert_eq!(res.is_error, Some(true));

    // 13. Clean shutdown
    mock_handle.abort();
    client.cancel().await.expect("client cancel");
    let _ = server_task.await;
}

#[tokio::test]
async fn download_tile_and_auto_download_end_to_end() {
    use brouter_core::{RoutingEngine, RoutingRequest, WaypointInput};
    use brouter_expressions::{CompiledProfile, LookupMetadata};
    use brouter_server::download::{
        DownloadOnDemandSegmentSource, DownloadOutcome, build_download_client, download_tile,
    };

    let tmp = common::temp_dir("brouter_dl_e2e");
    let source_seg_dir = tmp.path().join("mirror_segments");
    let cli_dl_dir = tmp.path().join("cli_downloads");
    let auto_dl_dir = tmp.path().join("auto_downloads");

    common::build_dreieich_segments(&source_seg_dir);

    // Serve valid .rd5 files + a corrupt W5_N50.rd5 tile from a local Axum mirror
    let mirror_dir = source_seg_dir.clone();
    let mirror_app = axum::Router::new().route(
        "/segments4/{file}",
        axum::routing::get(move |axum::extract::Path(file): axum::extract::Path<String>| {
            let dir = mirror_dir.clone();
            async move {
                if file == "W5_N50.rd5" {
                    return (axum::http::StatusCode::OK, b"not a valid rd5 file".to_vec());
                }
                match fs::read(dir.join(&file)) {
                    Ok(bytes) => (axum::http::StatusCode::OK, bytes),
                    Err(_) => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mirror_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mirror_app).await;
    });
    let base_url = format!("http://{addr}/segments4");

    // 1. Explicit download verifies CRC32 and skips on second run unless force=true
    let client = build_download_client().unwrap();
    let out = download_tile(&client, &base_url, &cli_dl_dir, "E5_N50", false)
        .await
        .expect("download E5_N50");
    assert!(matches!(out, DownloadOutcome::Downloaded { .. }));
    let out2 = download_tile(&client, &base_url, &cli_dl_dir, "E5_N50", false)
        .await
        .expect("second download skips");
    assert!(matches!(out2, DownloadOutcome::AlreadyExists(_)));

    // 2. Corrupt tile is rejected and leaves no file behind
    let corrupt_err = download_tile(&client, &base_url, &cli_dl_dir, "W5_N50", false).await;
    assert!(corrupt_err.is_err());
    assert!(!cli_dl_dir.join("W5_N50.rd5").exists());

    // 3. Auto-download segment source fetches E5_N50 & E5_N45 transparently on route()
    let file_src = Arc::new(FileSegmentSource::new(&auto_dl_dir));
    let auto_src = Arc::new(
        DownloadOnDemandSegmentSource::new(file_src, base_url, tokio::runtime::Handle::current())
            .unwrap(),
    ) as Arc<dyn SegmentSource>;
    let profiles_dir = common::profiles_dir();
    let lookups = Arc::new(LookupMetadata::from_file(profiles_dir.join("lookups.dat")).unwrap());
    let profile = Arc::new(
        CompiledProfile::from_file(
            profiles_dir.join("trekking.brf"),
            lookups,
            &std::collections::HashMap::new(),
        )
        .unwrap(),
    );
    let req = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
        WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
    ]);
    let auto_src_clone = Arc::clone(&auto_src);
    let profile_clone = Arc::clone(&profile);
    let out = tokio::task::spawn_blocking(move || {
        RoutingEngine::new(auto_src_clone, profile_clone).route(&req)
    })
    .await
    .unwrap()
    .expect("auto-download route succeeded");
    assert!(out.track.as_ref().unwrap().distance > 500);
    assert!(auto_dl_dir.join("E5_N50.rd5").is_file());
    assert!(auto_dl_dir.join("E5_N45.rd5").is_file());

    // 4. Overlapping soft no-gos combine additively regardless of ordering
    let circle_soft = brouter_core::NogoArea::circle(
        "c1",
        brouter_util::RawCoord::from_lon_lat(8.7220, 50.0005),
        120.0,
        Some(500.0),
    );
    let poly_zero = brouter_core::NogoArea::polygon(
        "p1",
        vec![
            brouter_util::RawCoord::from_lon_lat(8.7200, 49.9970),
            brouter_util::RawCoord::from_lon_lat(8.7250, 49.9970),
            brouter_util::RawCoord::from_lon_lat(8.7250, 50.0030),
            brouter_util::RawCoord::from_lon_lat(8.7200, 50.0030),
        ],
        true,
        Some(0.0),
    );
    let mut r_ab = RoutingRequest::new(vec![
        WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
        WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
    ]);
    r_ab.nogos = vec![circle_soft.clone(), poly_zero.clone()];
    let mut r_ba = r_ab.clone();
    r_ba.nogos = vec![poly_zero, circle_soft];

    let src_ab = Arc::clone(&auto_src);
    let prof_ab = Arc::clone(&profile);
    let (res_ab, res_ba) = tokio::task::spawn_blocking(move || {
        let a = RoutingEngine::new(Arc::clone(&src_ab), Arc::clone(&prof_ab))
            .route(&r_ab)
            .unwrap();
        let b = RoutingEngine::new(src_ab, prof_ab).route(&r_ba).unwrap();
        (a, b)
    })
    .await
    .unwrap();
    assert_eq!(
        res_ab.track.as_ref().unwrap().cost,
        res_ba.track.as_ref().unwrap().cost
    );
    assert_eq!(
        res_ab.track.as_ref().unwrap().distance,
        res_ba.track.as_ref().unwrap().distance
    );

    // 5. CLI `--bbox` accepts negative western longitudes without being parsed as flags
    use clap::Parser;
    let parsed_cli = brouter_server::cli::Cli::try_parse_from([
        "brouter",
        "download",
        "--output",
        "/tmp/segs",
        "--bbox",
        "-10,40,5,50",
    ])
    .expect("negative bbox must parse cleanly");
    assert!(matches!(
        parsed_cli.command,
        brouter_server::cli::Commands::Download { bbox: Some(ref b), .. } if b == "-10,40,5,50"
    ));

    mirror_handle.abort();
}

#[tokio::test]
async fn mcp_stdio_subprocess_handshake_and_clean_eof() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_brouter");
    let mut child = Command::new(bin)
        .args([
            "mcp",
            "--segments",
            "../../fixtures/map-creator",
            "--profiles",
            "../../fixtures/profiles2",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn brouter mcp");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    // Send MCP initialize JSON-RPC request
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "test-client", "version": "0.1.0"}
        }
    });
    stdin
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    // First line on stdout MUST be valid JSON-RPC (proving tracing logs went to stderr!)
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let resp: serde_json::Value =
        serde_json::from_str(line.trim()).expect("stdout line must be clean JSON-RPC");
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["serverInfo"]["name"], "brouter-rust");

    // Closing stdin should terminate cleanly with exit status 0
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("brouter mcp exited promptly on EOF")
        .expect("wait child");
    assert!(status.success(), "expected clean exit, got {status}");
}

#[tokio::test]
async fn mcp_streamable_http_stateless_mode_and_security() {
    use brouter_server::http::{AppState, McpHttpConfig, build_router};
    use clap::Parser;
    use tokio::sync::Semaphore;

    // 1. CLI parses `--mcp-stateless` cleanly alongside public MCP flags
    let parsed_cli = brouter_server::cli::Cli::try_parse_from([
        "brouter",
        "serve",
        "--segments",
        "/data/segments",
        "--profiles",
        "/app/profiles",
        "--mcp-stateless",
        "--mcp-allowed-host",
        "brouter.courses",
        "--mcp-allowed-host",
        "brouter-api-12345.europe-west1.run.app",
        "--mcp-allowed-origin",
        "https://brouter.courses",
        "--mcp-bearer-token",
        "test-secret-token",
    ])
    .expect("serve --mcp-stateless must parse cleanly");
    assert!(matches!(
        parsed_cli.command,
        brouter_server::cli::Commands::Serve {
            runtime: brouter_server::cli::CommonRuntimeArgs { export_dir: None, .. },
            mcp_stateless: true,
            no_mcp: false,
            ..
        }
    ));

    let tmp = common::temp_dir("brouter_mcp_stateless");
    let seg_dir = tmp.path().join("segments");
    fs::create_dir_all(&seg_dir).unwrap();
    let profiles = common::new_profile_store(None);

    let app = build_router(AppState {
        segments: Arc::new(FileSegmentSource::new(&seg_dir)),
        profiles,
        concurrency: Arc::new(Semaphore::new(2)),
        max_running_time: Duration::from_secs(30),
        route_cache_bytes: 64 * 1024 * 1024,
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: Some(McpHttpConfig {
            allowed_hosts: vec![
                "127.0.0.1".into(),
                "brouter.courses".into(),
                "brouter-api-12345.europe-west1.run.app".into(),
            ],
            allowed_origins: vec!["https://brouter.courses".into()],
            bearer_token: Some("test-secret-token".into()),
            ui_base_url: Some("https://brouter.courses".into()),
            export_dir: None,
            offline: true,
            stateless: true,
            ..McpHttpConfig::default()
        }),
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mcp_url = format!("http://{addr}/mcp");
    let token = Some("test-secret-token");
    let run_host = "brouter-api-12345.europe-west1.run.app";

    let list_tools_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });

    // 2. Missing Bearer token -> 401 Unauthorized
    let resp = post_mcp(&client, &mcp_url, run_host, None, &list_tools_body).await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. Disallowed Host header even with valid Bearer token -> 403 Forbidden
    let resp = post_mcp(&client, &mcp_url, "evil.example.com", token, &list_tools_body).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // 4. Proxied Cloud Run Host + valid Bearer: initialize returns single-shot JSON with no Mcp-Session-Id
    let init_resp = post_mcp(
        &client,
        &mcp_url,
        run_host,
        token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "stateless-test", "version": "0.1.0"}
            }
        }),
    )
    .await;
    assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
    assert!(
        init_resp.headers().get("mcp-session-id").is_none(),
        "stateless mode must not emit Mcp-Session-Id"
    );
    let ct = init_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        ct.starts_with("application/json"),
        "expected JSON response in stateless mode, got {ct}"
    );
    let init_json: serde_json::Value = init_resp.json().await.unwrap();
    assert_eq!(init_json["result"]["serverInfo"]["name"], "brouter-rust");

    // 5. Stateless tools/list works WITHOUT any Mcp-Session-Id header
    let tools_resp = post_mcp(&client, &mcp_url, run_host, token, &list_tools_body).await;
    assert_eq!(tools_resp.status(), reqwest::StatusCode::OK);
    let tools_json: serde_json::Value = tools_resp.json().await.unwrap();
    let tools = tools_json["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(
        tools.iter().any(|t| t["name"] == "plan_route"),
        "plan_route must be advertised"
    );

    // 6. Stateless tools/call (`list_profiles`) succeeds with no session state
    let call_resp = post_mcp(
        &client,
        &mcp_url,
        "brouter.courses",
        token,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_profiles",
                "arguments": {}
            }
        }),
    )
    .await;
    assert_eq!(call_resp.status(), reqwest::StatusCode::OK);
    let call_json: serde_json::Value = call_resp.json().await.unwrap();
    assert_eq!(call_json["result"]["isError"], false);
    assert!(
        call_json["result"]["structuredContent"]["profiles"]
            .as_array()
            .is_some_and(|p| !p.is_empty()),
        "list_profiles must return profiles"
    );

    // 7. `export_route_gpx` returns clean tool error when `--export-dir` is omitted
    let export_resp = post_mcp(
        &client,
        &mcp_url,
        "brouter.courses",
        token,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "export_route_gpx",
                "arguments": {
                    "profile": "trekking",
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "filename": "test.gpx"
                }
            }
        }),
    )
    .await;
    assert_eq!(export_resp.status(), reqwest::StatusCode::OK);
    let export_json: serde_json::Value = export_resp.json().await.unwrap();
    assert_eq!(export_json["result"]["isError"], true);
    let err_text = export_json["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        err_text.contains("GPX file export is disabled"),
        "unexpected export_route_gpx error: {err_text}"
    );

    // 8. GET and DELETE return 405 Method Not Allowed (Allow: POST) in stateless mode
    let get_resp = client
        .get(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "text/event-stream")
        .header("Host", "brouter.courses")
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        get_resp
            .headers()
            .get(reqwest::header::ALLOW)
            .and_then(|v| v.to_str().ok()),
        Some("POST")
    );

    let del_resp = client
        .delete(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Host", "brouter.courses")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    server_handle.abort();
}

async fn post_mcp_with_headers(
    client: &reqwest::Client,
    url: &str,
    host: &str,
    token: Option<&str>,
    accept_encoding: Option<&str>,
    body: &serde_json::Value,
) -> reqwest::Response {
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("Host", host);
    if let Some(tok) = token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    if let Some(ae) = accept_encoding {
        req = req.header("Accept-Encoding", ae);
    }
    req.json(body).send().await.unwrap()
}

fn gunzip(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(raw), &mut out).unwrap();
    out
}

#[tokio::test]
async fn mcp_streamable_http_compresses_json_but_not_sse() {
    use brouter_server::http::{AppState, McpHttpConfig, build_router};
    use tokio::sync::Semaphore;

    let tmp = common::temp_dir("brouter_mcp_gzip");
    let seg_dir = tmp.path().join("segments");
    fs::create_dir_all(&seg_dir).unwrap();
    let profiles = common::new_profile_store(None);

    let make_app = {
        let seg_dir = seg_dir.clone();
        let profiles = Arc::clone(&profiles);
        move |stateless: bool| {
            build_router(AppState {
                segments: Arc::new(FileSegmentSource::new(&seg_dir)),
                profiles: Arc::clone(&profiles),
                concurrency: Arc::new(Semaphore::new(2)),
                max_running_time: Duration::from_secs(30),
                route_cache_bytes: 64 * 1024 * 1024,
                use_rfc_mime_type: false,
                ui_dist_dir: None,
                mcp: Some(McpHttpConfig {
                    allowed_hosts: vec!["127.0.0.1".into(), "brouter.courses".into()],
                    allowed_origins: vec!["https://brouter.courses".into()],
                    bearer_token: Some("test-secret-token".into()),
                    offline: true,
                    stateless,
                    ..McpHttpConfig::default()
                }),
            })
        }
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make_app1 = make_app.clone();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, make_app1(true)).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mcp_url = format!("http://{addr}/mcp");
    let token = Some("test-secret-token");
    let host = "127.0.0.1";
    let list_profiles = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "list_profiles", "arguments": {}}
    });

    // 1. No Accept-Encoding, identity and gzip;q=0 stay uncompressed and identical.
    let plain = post_mcp_with_headers(&client, &mcp_url, host, token, None, &list_profiles).await;
    assert_eq!(plain.status(), reqwest::StatusCode::OK);
    assert!(plain.headers().get("content-encoding").is_none());
    let plain_body = plain.bytes().await.unwrap();

    for ae in ["identity", "gzip;q=0", "deflate, gzip;q=0"] {
        let resp =
            post_mcp_with_headers(&client, &mcp_url, host, token, Some(ae), &list_profiles).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(
            resp.headers().get("content-encoding").is_none(),
            "Accept-Encoding: {ae} must not be compressed"
        );
        assert_eq!(resp.bytes().await.unwrap(), plain_body);
    }

    // 2. Accept-Encoding: gzip compresses JSON, decompressed body is byte-identical.
    let gz =
        post_mcp_with_headers(&client, &mcp_url, host, token, Some("gzip"), &list_profiles).await;
    assert_eq!(gz.status(), reqwest::StatusCode::OK);
    assert_eq!(
        gz.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let vary = gz
        .headers()
        .get("vary")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        vary.to_ascii_lowercase().contains("accept-encoding"),
        "compressed response must Vary: Accept-Encoding, got {vary:?}"
    );
    let gz_raw = gz.bytes().await.unwrap();
    assert!(gz_raw.len() < plain_body.len());
    assert_eq!(gunzip(&gz_raw), plain_body);

    // 3. Error answers stay uncompressed and keep their status/headers.
    let unauth =
        post_mcp_with_headers(&client, &mcp_url, host, None, Some("gzip"), &list_profiles).await;
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(unauth.headers().get("content-encoding").is_none());
    assert_eq!(unauth.headers().get("www-authenticate").unwrap(), "Bearer");
    let forbidden = post_mcp_with_headers(
        &client,
        &mcp_url,
        "evil.example.com",
        token,
        Some("gzip"),
        &list_profiles,
    )
    .await;
    assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(forbidden.headers().get("content-encoding").is_none());

    server_handle.abort();

    // 4. Non-stateless SSE responses are sent identity-encoded even when gzip is accepted.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make_app2 = make_app.clone();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, make_app2(false)).await;
    });
    let mcp_url = format!("http://{addr}/mcp");
    let init = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "gzip-test", "version": "0.1.0"}
        }
    });
    let sse = post_mcp_with_headers(&client, &mcp_url, host, token, Some("gzip"), &init).await;
    assert_eq!(sse.status(), reqwest::StatusCode::OK);
    let ct = sse.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(
        ct.starts_with("text/event-stream"),
        "expected SSE content type, got {ct}"
    );
    assert!(
        sse.headers().get("content-encoding").is_none(),
        "SSE must never be compressed"
    );
    let body = sse.text().await.unwrap();
    assert!(
        body.contains("\"serverInfo\""),
        "expected initialize event in SSE body: {body}"
    );

    server_handle.abort();
}

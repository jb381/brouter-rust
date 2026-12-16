//! End-to-end MCP client <-> server protocol integration tests over an in-memory duplex transport.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_mcp::{BrouterMcpServer, McpConfig, ProfileRepository};
use brouter_server::http::OPENAPI_YAML;
use brouter_server::profiles::ProfileStore;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use serde_json::json;

#[tokio::test]
async fn mcp_protocol_tools_and_resources_end_to_end() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_mcp_e2e_{nonce}"));
    let seg_dir = tmp.join("segments");
    let custom_dir = tmp.join("custom");
    let export_dir = tmp.join("exports");
    fs::create_dir_all(&export_dir).unwrap();

    // Start a tiny local mock Photon server so `geocode` is tested deterministically offline
    let mock_photon_app = axum::Router::new().route(
        "/api",
        axum::routing::get(|| async {
            axum::Json(json!({
                "type": "FeatureCollection",
                "features": [{
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [8.720897, 50.002515] },
                    "properties": {
                        "name": "Dreieich-Sprendlingen",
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
        }),
    );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_photon_app).await;
    });

    // Compile real Dreieich .rd5 test segments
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
        .expect("ProfileStore::new"),
    ) as Arc<dyn ProfileRepository>;

    let segments = Arc::new(FileSegmentSource::new(&seg_dir)) as Arc<dyn SegmentSource>;

    let server = BrouterMcpServer::new(
        segments,
        profiles,
        McpConfig {
            max_concurrency: 2,
            timeout: Duration::from_secs(30),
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

    // 3. Call list_profiles (filtered to bikes)
    let res = client
        .call_tool(
            CallToolRequestParams::new("list_profiles")
                .with_arguments(json!({"mode": "bike"}).as_object().unwrap().clone()),
        )
        .await
        .expect("list_profiles");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("structured_content");
    assert!(sc["count"].as_u64().unwrap() >= 4);

    // 4. Call list_segments
    let res = client
        .call_tool(CallToolRequestParams::new("list_segments"))
        .await
        .expect("list_segments");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("structured_content");
    assert_eq!(sc["count"], 2);

    // 5. Call plan_route across Dreieich segment boundary
    let res = client
        .call_tool(
            CallToolRequestParams::new("plan_route").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515, "name": "Start"},
                        {"lon": 8.723658, "lat": 49.997510, "name": "End"}
                    ],
                    "profile": "trekking",
                    "include_gpx": true
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("plan_route");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("structured_content");
    assert!(sc["distance_m"].as_i64().unwrap() > 500);
    assert!(sc["ui_permalink"].as_str().unwrap().starts_with("http://127.0.0.1:17777/#map="));
    assert!(sc["gpx"].as_str().unwrap().contains("<gpx"));

    // 6. Call get_point_info
    let res = client
        .call_tool(
            CallToolRequestParams::new("get_point_info").with_arguments(
                json!({
                    "points": [{"lon": 8.720897, "lat": 50.002515}],
                    "profile": "trekking"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("get_point_info");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("structured_content");
    let first = &sc["results"][0];
    assert!(first["error"].is_null());
    assert!(first["elevation_m"].as_f64().is_some());

    // 7. Call plan_roundtrip and verify its ui_permalink contains >= 2 loop waypoints
    let res = client
        .call_tool(
            CallToolRequestParams::new("plan_roundtrip").with_arguments(
                json!({
                    "start": {"lon": 8.720897, "lat": 50.002515},
                    "radius_km": 0.4,
                    "loop_points": 3,
                    "profile": "trekking"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("plan_roundtrip");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("roundtrip structured_content");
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
    let trekking_src = fs::read_to_string("../../fixtures/profiles2/trekking.brf").unwrap();
    let res = client
        .call_tool(
            CallToolRequestParams::new("validate_profile").with_arguments(
                json!({
                    "source": trekking_src,
                    "save": true
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("validate_profile save");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("structured_content");
    let saved_id = sc["saved_profile_id"].as_str().unwrap().to_owned();
    assert!(saved_id.starts_with("custom_"));

    let res = client
        .call_tool(
            CallToolRequestParams::new("plan_route").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "profile": saved_id
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("plan_route with saved custom profile");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("custom route structured_content");
    assert!(sc["distance_m"].as_i64().unwrap() > 500);

    // 9. Invalid profile produces a tool-level error (`is_error = true`), not a protocol crash
    let res = client
        .call_tool(
            CallToolRequestParams::new("validate_profile").with_arguments(
                json!({
                    "source": "---context:way\nassign costfactor divide 1 0\n",
                    "save": false
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("validate_profile invalid");
    assert_eq!(res.is_error, Some(true));

    // 10. Call geocode against local mock Photon server
    let res = client
        .call_tool(
            CallToolRequestParams::new("geocode").with_arguments(
                json!({ "query": "Dreieich", "limit": 3 })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("geocode");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("geocode structured_content");
    assert_eq!(sc["provider"], "photon");
    assert_eq!(sc["results"].as_array().unwrap().len(), 1);
    assert_eq!(sc["results"][0]["bbox"]["min_lat"], 49.99);
    assert_eq!(sc["results"][0]["bbox"]["max_lat"], 50.02);

    // 11. Call plan_route with a nogo_polygon
    let res = client
        .call_tool(
            CallToolRequestParams::new("plan_route").with_arguments(
                json!({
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
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("plan_route with nogo_polygon");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("polygon route");
    assert!(sc["distance_m"].as_i64().unwrap() > 500);
    assert!(sc["ui_permalink"].is_null());

    // 12. Call export_route_gpx: writes cleanly, blocks overwrite by default, allows overwrite=true, rejects traversal
    let res = client
        .call_tool(
            CallToolRequestParams::new("export_route_gpx").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "filename": "dreieich-test.gpx",
                    "profile": "trekking",
                    "track_name": "Dreieich Test"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("export_route_gpx");
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.expect("export_route_gpx sc");
    assert_eq!(sc["filename"], "dreieich-test.gpx");
    assert!(sc["bytes_written"].as_u64().unwrap() > 200);
    let written = fs::read_to_string(export_dir.join("dreieich-test.gpx")).unwrap();
    assert!(written.contains("<gpx"));
    assert!(written.contains("<trkpt"));

    // Second call with overwrite=false must fail
    let res = client
        .call_tool(
            CallToolRequestParams::new("export_route_gpx").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "filename": "dreieich-test.gpx",
                    "overwrite": false
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("export_route_gpx no-overwrite");
    assert_eq!(res.is_error, Some(true));

    // Overwrite=true succeeds
    let res = client
        .call_tool(
            CallToolRequestParams::new("export_route_gpx").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "filename": "dreieich-test.gpx",
                    "overwrite": true
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("export_route_gpx overwrite");
    assert_ne!(res.is_error, Some(true));

    // Path traversal rejected
    let res = client
        .call_tool(
            CallToolRequestParams::new("export_route_gpx").with_arguments(
                json!({
                    "waypoints": [
                        {"lon": 8.720897, "lat": 50.002515},
                        {"lon": 8.723658, "lat": 49.997510}
                    ],
                    "filename": "../escape.gpx"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("export_route_gpx traversal");
    assert_eq!(res.is_error, Some(true));

    // 13. Clean shutdown
    mock_handle.abort();
    client.cancel().await.expect("client cancel");
    let _ = server_task.await;
    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn download_tile_and_auto_download_end_to_end() {
    use brouter_core::{RoutingEngine, RoutingRequest, WaypointInput};
    use brouter_expressions::{CompiledProfile, LookupMetadata};
    use brouter_server::download::{
        DownloadOnDemandSegmentSource, DownloadOutcome, build_download_client, download_tile,
    };

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_dl_e2e_{nonce}"));
    let source_seg_dir = tmp.join("mirror_segments");
    let cli_dl_dir = tmp.join("cli_downloads");
    let auto_dl_dir = tmp.join("auto_downloads");

    build_segments(&MapCreatorConfig {
        pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
        lookups_path: PathBuf::from("../../fixtures/profiles2/lookups.dat"),
        filter_profile_path: PathBuf::from("../../fixtures/profiles2/all.brf"),
        report_profile_path: Some(PathBuf::from("../../fixtures/profiles2/trekking.brf")),
        check_profile_path: Some(PathBuf::from("../../fixtures/profiles2/softaccess.brf")),
        elevation_dir: Some(PathBuf::from("../../fixtures/map-creator")),
        elevation_fallback_dir: None,
        output_dir: source_seg_dir.clone(),
        skip_encoding_check: true,
    })
    .expect("build_segments failed");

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
    let lookups =
        Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
    let profile = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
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
    let out = tokio::task::spawn_blocking(move || {
        RoutingEngine::new(auto_src_clone, profile).route(&req)
    })
    .await
    .unwrap()
    .expect("auto-download route succeeded");
    assert!(out.track.as_ref().unwrap().distance > 500);
    assert!(auto_dl_dir.join("E5_N50.rd5").is_file());
    assert!(auto_dl_dir.join("E5_N45.rd5").is_file());

    // 4. Overlapping soft no-gos combine additively regardless of ordering
    let lookups2 =
        Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
    let profile2 = Arc::new(
        CompiledProfile::from_file(
            "../../fixtures/profiles2/trekking.brf",
            lookups2,
            &std::collections::HashMap::new(),
        )
        .unwrap(),
    );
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
    let prof_ab = Arc::clone(&profile2);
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
    let _ = fs::remove_dir_all(&tmp);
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
            mcp_stateless: true,
            no_mcp: false,
            export_dir: None,
            ..
        }
    ));

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("brouter_mcp_stateless_{nonce}"));
    let seg_dir = tmp.join("segments");
    fs::create_dir_all(&seg_dir).unwrap();

    let profiles = Arc::new(
        ProfileStore::new(
            &PathBuf::from("../../fixtures/profiles2/lookups.dat"),
            PathBuf::from("../../fixtures/profiles2"),
            None,
            None,
        )
        .expect("ProfileStore"),
    );

    let app = build_router(AppState {
        segments: Arc::new(FileSegmentSource::new(&seg_dir)),
        profiles,
        concurrency: Arc::new(Semaphore::new(2)),
        max_running_time: Duration::from_secs(30),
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

    let list_tools_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });

    // 2. Missing Bearer token -> 401 Unauthorized
    let resp = client
        .post(&mcp_url)
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "brouter-api-12345.europe-west1.run.app")
        .json(&list_tools_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. Disallowed Host header even with valid Bearer token -> 403 Forbidden
    let resp = client
        .post(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "evil.example.com")
        .json(&list_tools_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // 4. Proxied Cloud Run Host + valid Bearer: initialize returns single-shot JSON with no Mcp-Session-Id
    let init_resp = client
        .post(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "brouter-api-12345.europe-west1.run.app")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "stateless-test", "version": "0.1.0"}
            }
        }))
        .send()
        .await
        .unwrap();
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
    let tools_resp = client
        .post(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "brouter-api-12345.europe-west1.run.app")
        .json(&list_tools_body)
        .send()
        .await
        .unwrap();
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
    let call_resp = client
        .post(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "brouter.courses")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_profiles",
                "arguments": {}
            }
        }))
        .send()
        .await
        .unwrap();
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
    let export_resp = client
        .post(&mcp_url)
        .header("Authorization", "Bearer test-secret-token")
        .header("Accept", "application/json, text/event-stream")
        .header("Host", "brouter.courses")
        .json(&json!({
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
        }))
        .send()
        .await
        .unwrap();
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
    let _ = fs::remove_dir_all(&tmp);
}

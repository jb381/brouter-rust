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

    // 10. Clean shutdown
    client.cancel().await.expect("client cancel");
    let _ = server_task.await;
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

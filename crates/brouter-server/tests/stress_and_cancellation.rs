//! Concurrency/cancellation storm tests, live atomic tile hot-swap & corruption rejection,
//! and adversarial `.rd5` / `.df5` / geometry fuzz-resilience tests.

mod common;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use brouter_mapaccess::{
    FileSegmentSource, PhysicalFile, SegmentReader, SegmentSource, decode_geometry,
    rd5_diff::apply_rd5_diff, source::MemorySegmentReader,
};
use brouter_server::http::{AppState, McpHttpConfig, build_router};
use brouter_util::RawCoord;
use tokio::sync::Semaphore;

/// Linux moves the time of changed files on every few milliseconds only. The server notices a
/// second swap at the same time up to a second later, because it looks at the folder's time.
async fn next_file_time() {
    tokio::time::sleep(Duration::from_millis(30)).await;
}

#[tokio::test]
async fn concurrency_cancellation_storm_and_atomic_tile_hotswap() {
    let tmp = common::temp_dir("brouter_stress");
    let seg_dir = tmp.path().join("segments");
    let custom_dir = tmp.path().join("custom");
    common::build_dreieich_segments(&seg_dir);
    let profiles = common::new_profile_store(Some(custom_dir));

    let concurrency = Arc::new(Semaphore::new(2));
    let app = build_router(AppState {
        segments: Arc::new(FileSegmentSource::new(&seg_dir)),
        profiles,
        concurrency: Arc::clone(&concurrency),
        max_running_time: Duration::from_secs(30),
        route_cache_bytes: 64 * 1024 * 1024,
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: Some(McpHttpConfig::default()),
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let route_url = format!(
        "http://{addr}/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&format=geojson"
    );

    // 1. Storm: 20 concurrent requests where half are aborted mid-flight via short client timeout
    let mut handles = Vec::new();
    for i in 0..20 {
        let url = route_url.clone();
        let c = if i % 2 == 0 {
            reqwest::Client::builder()
                .timeout(Duration::from_millis(2 + (i % 5) as u64))
                .build()
                .unwrap()
        } else {
            client.clone()
        };
        handles.push(tokio::spawn(async move {
            let res = c.get(&url).send().await;
            (i % 2 == 0, res)
        }));
    }

    let mut long_ok = 0usize;
    for h in handles {
        let (was_short_timeout, res) = h.await.unwrap();
        match res {
            Ok(resp) => {
                assert_ne!(
                    resp.status().as_u16(),
                    500,
                    "server must never return 500 under cancellation storm"
                );
                if !was_short_timeout {
                    assert!(
                        resp.status().is_success(),
                        "non-aborted request returned {}",
                        resp.status()
                    );
                    long_ok += 1;
                }
            }
            Err(_) => {
                assert!(
                    was_short_timeout,
                    "non-aborted request unexpectedly failed during storm"
                );
            }
        }
    }
    assert_eq!(long_ok, 10, "all 10 non-aborted requests must succeed");

    // 1b. Deterministic permit-acquired cancellation: saturate both permits with slow/long
    //     routes, wait until both permits are actually held, then abort the in-flight HTTP
    //     futures and verify both permits are released cleanly.
    let mut held_handles = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        let url = format!(
            "http://{addr}/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&alternativeidx=2&format=geojson"
        );
        held_handles.push(tokio::spawn(async move {
            let _ = c.get(&url).send().await;
        }));
    }
    let acquire_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while concurrency.available_permits() == 2 && tokio::time::Instant::now() < acquire_deadline {
        tokio::task::yield_now().await;
    }
    for h in held_handles {
        h.abort();
    }

    // 2. Verify zero semaphore permit leaks after storm & explicit aborts settle
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while concurrency.available_permits() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        concurrency.available_permits(),
        2,
        "semaphore permits leaked after cancellation storm"
    );

    // 3. Atomic tile hot-swap while serving live traffic
    let tile_path = seg_dir.join("E5_N50.rd5");
    let valid_bytes = fs::read(&tile_path).unwrap();
    let swap_tmp = seg_dir.join("E5_N50.rd5.swap");
    fs::write(&swap_tmp, &valid_bytes).unwrap();
    fs::rename(&swap_tmp, &tile_path).unwrap();

    let resp = client.get(&route_url).send().await.unwrap();
    assert_eq!(
        resp.status().as_u16(),
        200,
        "route must succeed after atomic tile swap"
    );

    // 4. Corrupted tile replacement (bit flip in top index header -> CRC mismatch) is rejected cleanly
    let mut corrupt = valid_bytes.clone();
    corrupt[0] ^= 0xFF;
    next_file_time().await;
    fs::write(&swap_tmp, &corrupt).unwrap();
    fs::rename(&swap_tmp, &tile_path).unwrap();

    let bad_resp = client.get(&route_url).send().await.unwrap();
    assert!(
        bad_resp.status().is_client_error() || bad_resp.status().is_server_error(),
        "corrupted tile should be rejected cleanly, got {}",
        bad_resp.status()
    );

    // Restoring valid tile recovers cleanly
    next_file_time().await;
    fs::write(&swap_tmp, &valid_bytes).unwrap();
    fs::rename(&swap_tmp, &tile_path).unwrap();
    let ok_again = client.get(&route_url).send().await.unwrap();
    assert_eq!(
        ok_again.status().as_u16(),
        200,
        "route must recover after restoring valid tile"
    );

    server_handle.abort();
}

#[test]
fn adversarial_rd5_delta_and_geometry_fuzz_never_panics() {
    let mut seed: u64 = 0xD00D_F00D;
    let mut next_u64 = || {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };

    let mut transfer_buf = Vec::new();
    let src = RawCoord::new(188_500_000, 140_500_000);
    let dst = RawCoord::new(188_501_000, 140_501_000);

    // 250 random adversarial byte buffers across OsmFile, verify_rd5_bytes, decode_geometry, apply_delta
    for i in 0..250 {
        let len = match i {
            0 => 0,
            1 => 1,
            2 => 4,
            3 => 199,
            4 => 200,
            5 => 204,
            _ => (next_u64() % 512) as usize,
        };
        let buf: Vec<u8> = (0..len).map(|_| (next_u64() & 0xFF) as u8).collect();

        let reader: Arc<dyn SegmentReader> =
            Arc::new(MemorySegmentReader::new("fuzz.rd5", buf.clone()));
        if let Ok(pf) = PhysicalFile::open(Arc::clone(&reader), None) {
            let _ = pf.check_integrity();
        }
        let _ = decode_geometry(&buf, src, 400, dst, 420, i % 2 == 0, &mut transfer_buf);
        let _ = apply_rd5_diff(Arc::clone(&reader), reader);
    }

    // Verify FileSegmentSource + PhysicalFile safely reject truncated files on disk
    let tmp = common::temp_dir("brouter_fuzz_seg");
    fs::create_dir_all(tmp.path()).unwrap();
    fs::write(tmp.path().join("E5_N50.rd5"), vec![0xFFu8; 64]).unwrap();
    let fs_src = FileSegmentSource::new(tmp.path());
    let reader = fs_src
        .open_segment("E5_N50")
        .unwrap()
        .expect("segment exists");
    assert!(PhysicalFile::open(reader, None).is_err());
}

#[tokio::test]
async fn auto_download_yields_permits_and_honors_cancellation_promptly() {
    use axum::Router;
    use axum::routing::get;
    use brouter_server::download::DownloadOnDemandSegmentSource;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    let tmp = common::temp_dir("brouter_autodl_nonstarve");
    let seg_dir = tmp.path().join("segments");
    let custom_dir = tmp.path().join("custom");
    common::build_dreieich_segments(&seg_dir);
    let profiles = common::new_profile_store(Some(custom_dir));

    // Local mock tile mirror that stalls on E10_N50.rd5 for 10s
    let mirror_hits = Arc::new(AtomicUsize::new(0));
    let mirror_hits_srv = Arc::clone(&mirror_hits);
    let mirror_app = Router::new().route(
        "/{tile}",
        get(move || {
            let hits = Arc::clone(&mirror_hits_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(10)).await;
                axum::http::StatusCode::NOT_FOUND
            }
        }),
    );
    let mirror_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mirror_addr = mirror_listener.local_addr().unwrap();
    let mirror_handle = tokio::spawn(async move {
        let _ = axum::serve(mirror_listener, mirror_app).await;
    });

    let file_source = Arc::new(FileSegmentSource::new(&seg_dir));
    let auto_source = Arc::new(
        DownloadOnDemandSegmentSource::new(
            file_source,
            format!("http://{mirror_addr}"),
            tokio::runtime::Handle::current(),
        )
        .unwrap(),
    );

    let concurrency = Arc::new(Semaphore::new(2));
    let app = build_router(AppState {
        segments: auto_source,
        profiles,
        concurrency: Arc::clone(&concurrency),
        max_running_time: Duration::from_secs(30),
        route_cache_bytes: 64 * 1024 * 1024,
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: None,
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();

    // 1. Launch 4 concurrent requests touching missing/stalled tile E10_N50 (2x permit cap!)
    let missing_url = format!(
        "http://{addr}/brouter?lonlats=11.0,51.0|11.05,51.05&profile=trekking&format=geojson"
    );
    let mut stalled = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        let u = missing_url.clone();
        stalled.push(tokio::spawn(async move {
            let _ = c.get(&u).send().await;
        }));
    }

    // Wait until the slow mirror download has started
    let wait_start = Instant::now();
    while mirror_hits.load(Ordering::SeqCst) == 0 && wait_start.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        mirror_hits.load(Ordering::SeqCst) >= 1,
        "expected auto-download to hit mock mirror"
    );
    // Give waiters a moment to enter ensure_tile and yield their permits
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 2. Verify cached routes and custom profile uploads are NOT starved while 4 downloads stall!
    let cached_url = format!(
        "http://{addr}/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&format=geojson"
    );
    let t0 = Instant::now();
    let cached_resp = client.get(&cached_url).send().await.unwrap();
    let cached_ms = t0.elapsed().as_millis();
    assert_eq!(
        cached_resp.status().as_u16(),
        200,
        "cached route must not starve during stalled tile downloads"
    );
    assert!(
        cached_ms < 2000,
        "cached route took {cached_ms} ms while 4 downloads stalled (expected < 2000 ms)"
    );

    let upload_t0 = Instant::now();
    let upload_resp = client
        .post(format!("http://{addr}/brouter/profile"))
        .body("---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n")
        .send()
        .await
        .unwrap();
    assert_eq!(upload_resp.status().as_u16(), 200);
    assert!(
        upload_t0.elapsed() < Duration::from_secs(2),
        "profile upload must not starve during stalled tile downloads"
    );

    // 3. Abort all 4 stalled requests and verify permits & workers release promptly (not 30s!)
    let cancel_t0 = Instant::now();
    for h in stalled {
        h.abort();
    }
    while concurrency.available_permits() < 2 && cancel_t0.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        concurrency.available_permits(),
        2,
        "all permits must be available immediately after cancelling stalled download waiters"
    );

    server_handle.abort();
    mirror_handle.abort();
}

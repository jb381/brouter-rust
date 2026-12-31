//! The server keeps no memory from one request to the next, and its route cache keeps to its
//! budget. So does the cache of compiled profiles.
//!
//! This is a separate test program because its allocator counts everything in the process.

mod common;
#[path = "routing_harness/world.rs"]
mod world;

use std::alloc::System;
use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::source::SegmentBounds;
use brouter_mapaccess::{MemorySegmentSource, Result as MapResult, SegmentReader, SegmentSource};
use brouter_server::ProfileStore;
use brouter_server::http::{AppState, build_router};
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use world::{CENTER, Rng, World, offset};

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Small, so that every round pushes older routes out.
const CACHE_BYTES: usize = 1 << 20;
const WARM_UP: u64 = 2;
const ROUNDS: u64 = 40;
/// Measured: without a leak, the numbers move by less than 1 KiB. This leaves room for
/// collections that grow differently from run to run, and still finds 400 bytes per round.
const TOLERANCE_BYTES: i64 = 16 << 10;
const WORKERS: usize = 2;
const UPLOADS: usize = 20;

/// The allocator counts for the whole process, so the tests take turns.
fn my_turn() -> MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

fn live_bytes() -> usize {
    let stats = INSTRUMENTED_SYSTEM.stats();
    stats.bytes_allocated - stats.bytes_deallocated
}

/// The made-up map, with a revision so that the server caches routes.
#[derive(Debug)]
struct Map(MemorySegmentSource);

impl SegmentSource for Map {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.0.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.0.list_segments()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        (self.list_segments().into(), Some(1))
    }
}

struct Server {
    app: Router,
    workers: Arc<Semaphore>,
}

impl Server {
    fn new(
        map: &Arc<dyn SegmentSource>,
        profiles: &Arc<ProfileStore>,
        route_cache_bytes: usize,
    ) -> Self {
        let workers = Arc::new(Semaphore::new(WORKERS));
        let app = build_router(AppState {
            segments: Arc::clone(map),
            profiles: Arc::clone(profiles),
            concurrency: Arc::clone(&workers),
            max_running_time: std::time::Duration::from_secs(60),
            route_cache_bytes,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });
        Self { app, workers }
    }

    async fn get(&self, query: &str, expected: StatusCode) {
        let request = Request::get(format!("/brouter?{query}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            expected,
            "{query}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    async fn route(&self, query: &str) {
        self.get(query, StatusCode::OK).await;
    }

    /// Drops a request after polling it `polls` times: during the cache lookup after one, with
    /// the route under way after two.
    async fn abandon(&self, query: &str, polls: usize) {
        let request = Request::get(format!("/brouter?{query}"))
            .body(Body::empty())
            .unwrap();
        let mut answer = pin!(self.app.clone().oneshot(request));
        for poll in 0..polls {
            if poll > 0 {
                // There is one blocking thread, so this waits for the work started before.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            }
            tokio::select! {
                biased;
                _ = &mut answer => return,
                () = std::future::ready(()) => {}
            }
        }
    }

    async fn idle(&self) {
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert_eq!(self.workers.available_permits(), WORKERS);
    }
}

/// A point near the center of the region, `reach` raw units to each side at most.
fn point(rng: &mut Rng, reach: i32) -> String {
    let c = offset(
        CENTER,
        rng.range(-reach, reach),
        rng.range(-reach / 2, reach / 2),
    );
    let degrees = |v: i32| f64::from(v) / 1_000_000.0;
    format!(
        "{:.6},{:.6}",
        degrees(c.ilon - 180_000_000),
        degrees(c.ilat - 90_000_000)
    )
}

fn route_query(rng: &mut Rng, stops: usize, reach: i32) -> String {
    let lonlats: Vec<String> = (0..stops).map(|_| point(rng, reach)).collect();
    format!(
        "lonlats={}&profile=trekking&format=geojson",
        lonlats.join("%7C")
    )
}

/// The same mix of requests every time, except for the ones that must be new.
async fn round(server: &Server, number: u64) {
    let mut fixed = Rng::new(1);
    let mut new = Rng::new(1_000 + number);

    // Repeated: calculated once, then from the cache.
    let repeated = route_query(&mut fixed, 2, 60_000);
    for _ in 0..3 {
        server.route(&repeated).await;
    }
    // Other output formats of the same route.
    for format in ["gpx", "kml", "csv"] {
        server.route(&repeated.replace("geojson", format)).await;
    }
    server.route(&format!("{repeated}&alternativeidx=1")).await;

    // Never seen before.
    for stops in [2, 3] {
        server.route(&route_query(&mut new, stops, 60_000)).await;
    }

    // Profile settings: always new values, so compiled profiles get evicted too.
    let near = point(&mut fixed, 10_000);
    for i in 0..6 {
        server
            .route(&format!(
                "lonlats={near}&profile=trekking&engineMode=2&profile:uphillcost={}",
                number * 6 + i
            ))
            .await;
    }

    // Invalid requests.
    for query in [
        "profile=trekking".to_owned(),
        "lonlats=abc&profile=trekking".to_owned(),
        repeated.replace("trekking", "no-such-profile"),
        "lonlats=100.0,1.0%7C100.1,1.0&profile=trekking".to_owned(),
    ] {
        server.get(&query, StatusCode::BAD_REQUEST).await;
    }

    // Abandoned by the client.
    for polls in [1, 2] {
        server
            .abandon(&route_query(&mut new, 2, 60_000), polls)
            .await;
    }
    server.idle().await;

    // More than the cache holds, always the same, so every round ends with the same content.
    let mut flush = Rng::new(2);
    for _ in 0..16 {
        server.route(&route_query(&mut flush, 3, 80_000)).await;
    }
    server.idle().await;
}

/// Memory that goes away with the server: its route cache and little else.
fn held_by_server(server: Server) -> usize {
    let before = live_bytes();
    drop(server);
    before - live_bytes()
}

/// A profile of about the largest size that may be uploaded, with many of these lines.
fn largest_profile(global: impl Fn(usize) -> String, way: &str) -> String {
    const ENOUGH: usize = (512 << 10) - 3_000;
    let mut source = String::from("---context:global\n");
    while way.is_empty() && source.len() < ENOUGH {
        source += &global(source.len());
    }
    source += "---context:way\nassign costfactor = 1\n";
    while source.len() < ENOUGH {
        source += way;
    }
    source + "---context:node\nassign initialcost = 0\n"
}

#[test]
fn profiles_take_no_more_memory_than_counted() {
    let _turn = my_turn();
    let lookups = Arc::new(LookupMetadata::from_file(common::profiles_dir().join("lookups.dat")).unwrap());
    let options = "a,".repeat(1_000);
    let all_global = |line: &dyn Fn(usize) -> String| largest_profile(line, "");
    let all_way = |line: &str| largest_profile(|_| String::new(), line);
    let shapes = [
        ("tiny", "---context:way\nassign costfactor 1\n---context:node\nassign initialcost 0\n".to_owned()),
        ("trekking", std::fs::read_to_string(common::profiles_dir().join("trekking.brf")).unwrap()),
        ("variables", all_global(&|i| format!("assign v{i:x} = 1\n"))),
        ("short names", all_global(&|i| format!("assign {i:x} 1\n"))),
        ("long names", all_global(&|i| format!("assign {}{i} = 1\n", "v".repeat(1_000)))),
        ("parameters", all_global(&|i| format!("# %{i:x}% | | number\n"))),
        ("choices", all_global(&|i| format!("# %{i:x}% | | [{options}]\n"))),
        ("expressions", all_way("assign costfactor = add 1 costfactor\n")),
        ("negations", all_way("assign costfactor = not not not not not costfactor\n")),
    ];
    for (name, source) in shapes {
        let before = live_bytes();
        let profile = CompiledProfile::compile(name, &source, Arc::clone(&lookups), &HashMap::new(), false).unwrap();
        let taken = live_bytes() - before;
        let counted = profile.memory_bytes();
        assert!(taken <= counted, "{name}: {taken} bytes, but only {counted} counted");
        println!("{name}: {taken} of {counted}");
        drop(profile);

        // The store keeps 64 MiB of compiled profiles, and the uploaded text.
        let store = common::new_profile_store(None);
        let before = live_bytes();
        for i in 0..UPLOADS {
            let id = store.upload_custom(Some(&format!("custom_memory{i}")), &source).unwrap();
            store.get_compiled(&id, &HashMap::new()).unwrap();
        }
        let taken = live_bytes() - before;
        println!("{UPLOADS} times {name}: {taken}");
        let budget = (64 << 20) + UPLOADS * (source.len() + 1_000);
        assert!(taken <= budget, "{UPLOADS} times {name} takes {taken} bytes, more than {budget}");
    }
}

#[test]
fn requests_leave_nothing_behind_and_the_cache_keeps_its_budget() {
    let _turn = my_turn();
    // One blocking thread makes the order of the work, and with it the memory, repeatable.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let lookups =
            LookupMetadata::from_file(common::profiles_dir().join("lookups.dat")).unwrap();
        let map: Arc<dyn SegmentSource> =
            Arc::new(Map(world::memory_source(&World::build(7).encode(&lookups))));
        let profiles = common::new_profile_store(None);
        let server = Server::new(&map, &profiles, CACHE_BYTES);

        // The store keeps 128 compiled settings. Fill it, so later rounds only replace them.
        let near = point(&mut Rng::new(1), 10_000);
        for i in 0..128 {
            server
                .route(&format!(
                    "lonlats={near}&profile=trekking&engineMode=2&profile:downhillcost={i}"
                ))
                .await;
        }
        for number in 0..WARM_UP {
            round(&server, number).await;
        }

        let start = live_bytes();
        let mut growth = Vec::new();
        for number in WARM_UP..WARM_UP + ROUNDS {
            round(&server, number).await;
            growth.push(live_bytes() as i64 - start as i64);
        }
        println!("live bytes after the warm-up: {start}, growth per round: {growth:?}");
        assert!(
            *growth.last().unwrap() < TOLERANCE_BYTES,
            "memory grows with the number of requests: {growth:?}"
        );

        // The same requests with a cache too small for any route.
        let small = Server::new(&map, &profiles, 1 << 10);
        round(&small, WARM_UP + ROUNDS).await;
        let without = held_by_server(small);
        let with = held_by_server(server);
        let cache = with - without;
        println!("held by the server: {with} with the cache, {without} without");
        assert!(
            (CACHE_BYTES / 2..CACHE_BYTES * 3 / 2).contains(&cache),
            "a route cache of {CACHE_BYTES} bytes takes {cache}"
        );
    });
}

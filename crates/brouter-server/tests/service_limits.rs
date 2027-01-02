//! What the server does when it is full, out of time, abandoned, or cannot read the map.
//!
//! These tests check states, never speed: the test decides when a tile read may go on, so a
//! route runs exactly as long as needed.

mod common;
#[path = "routing_harness/world.rs"]
mod world;

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use brouter_core::{RoutingEngine, RoutingError};
use brouter_expressions::LookupMetadata;
use brouter_mapaccess::source::SegmentBounds;
use brouter_mapaccess::{
    DecodedTile, MapAccessError, MemorySegmentSource, OsmFile, Result as MapResult, SegmentReader,
    SegmentSource,
};
use brouter_server::http::{AppState, build_router};
use brouter_server::params::parse_route_params;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use world::{CENTER, World, offset};

/// Far above anything a working server needs. Reaching it means the test failed.
const PATIENCE: Duration = Duration::from_secs(20);

/// Under 5 km as the crow flies, so it may use the express worker.
const SHORT: [(i32, i32); 2] = [(-10_000, -8_000), (10_000, 8_000)];
/// Across the region.
const LONG: [(i32, i32); 2] = [(-80_000, -50_000), (80_000, 50_000)];
/// Short, long, short. The long leg in the middle is the one a cache can save.
const TOUR: [(i32, i32); 4] = [
    (-80_000, -50_000),
    (-60_000, -50_000),
    (60_000, 50_000),
    (80_000, 50_000),
];

#[derive(Debug, Default)]
struct Reads {
    count: u64,
    /// Reads from this one on wait until the gate opens.
    hold_from: Option<u64>,
    /// Reads from this one on fail.
    fail_from: Option<u64>,
    held: bool,
}

/// The made-up map behind a gate that counts, holds back, or fails tile reads.
#[derive(Debug)]
struct Map {
    inner: MemorySegmentSource,
    reads: Mutex<Reads>,
    gate: Condvar,
}

impl Map {
    fn new() -> Arc<Self> {
        static FILES: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
            let lookups = LookupMetadata::from_file(common::profiles_dir().join("lookups.dat"));
            World::build(7).encode(&lookups.unwrap())
        });
        Arc::new(Self {
            inner: world::memory_source(&FILES),
            reads: Mutex::default(),
            gate: Condvar::new(),
        })
    }

    fn count(&self) -> u64 {
        self.reads.lock().unwrap().count
    }

    /// Starts counting anew, holding back the `nth` read and all after it.
    fn hold_from(&self, nth: u64) {
        *self.reads.lock().unwrap() = Reads {
            hold_from: Some(nth),
            ..Reads::default()
        };
    }

    /// Starts counting anew, failing the `nth` read and all after it.
    fn fail_from(&self, nth: u64) {
        *self.reads.lock().unwrap() = Reads {
            fail_from: Some(nth),
            ..Reads::default()
        };
    }

    /// Lets all reads through again.
    fn open(&self) {
        let mut reads = self.reads.lock().unwrap();
        reads.hold_from = None;
        reads.fail_from = None;
        self.gate.notify_all();
    }

    /// Waits until a search is stuck at the gate.
    async fn a_read_is_held(&self) {
        eventually("a search reaches the gate", || {
            self.reads.lock().unwrap().held
        })
        .await;
    }
}

impl SegmentSource for Map {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        // Without a revision the server does not cache routes.
        (self.list_segments().into(), Some(1))
    }

    fn read_tile(
        &self,
        file: &Arc<OsmFile>,
        sub_idx: usize,
    ) -> MapResult<Option<Arc<DecodedTile>>> {
        let mut reads = self.reads.lock().unwrap();
        reads.count += 1;
        let nth = reads.count;
        if reads.hold_from.is_some_and(|from| nth >= from) {
            reads.held = true;
            // Gives up after a while, so a failing test ends instead of hanging.
            let (mut waited, result) = self
                .gate
                .wait_timeout_while(reads, 2 * PATIENCE, |r| r.hold_from.is_some())
                .unwrap();
            if result.timed_out() {
                waited.hold_from = None;
            }
            reads = waited;
        }
        if reads.fail_from.is_some_and(|from| nth >= from) {
            return Err(MapAccessError::Io(std::io::Error::other("broken disk")));
        }
        drop(reads);
        self.inner.read_tile(file, sub_idx)
    }
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    within(what, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, future)
        .await
        .unwrap_or_else(|_| panic!("gave up waiting: {what}"))
}

struct Server {
    app: Router,
    workers: Arc<Semaphore>,
    total: usize,
}

impl Server {
    fn new(map: &Arc<Map>, total: usize, route_cache_bytes: usize, limit: Duration) -> Self {
        let workers = Arc::new(Semaphore::new(total));
        let app = build_router(AppState {
            segments: Arc::clone(map) as Arc<dyn SegmentSource>,
            profiles: common::new_profile_store(None),
            concurrency: Arc::clone(&workers),
            max_running_time: limit,
            route_cache_bytes,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });
        Self {
            app,
            workers,
            total,
        }
    }

    /// Status and body of the answer to a route through `stops` in the requested format.
    fn get_format(
        &self,
        stops: &[(i32, i32)],
        format: &str,
    ) -> impl Future<Output = (StatusCode, String)> + use<> {
        let app = self.app.clone();
        let uri = uri_with_format(stops, format);
        async move {
            let request = Request::get(uri).body(Body::empty()).unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    }

    /// Status and body of the answer to a route through `stops`.
    fn get(&self, stops: &[(i32, i32)]) -> impl Future<Output = (StatusCode, String)> + use<> {
        self.get_format(stops, "geojson")
    }

    async fn ok(&self, stops: &[(i32, i32)]) -> String {
        let (status, body) = within("a route", self.get(stops)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn all_workers_return(&self) {
        eventually("the workers are given back", || {
            self.workers.available_permits() == self.total
        })
        .await;
    }
}

/// Request parameters for a route through `stops`, given as offsets from the region's center.
fn params(stops: &[(i32, i32)]) -> [(&'static str, String); 3] {
    let degrees = |v: i32| f64::from(v) / 1_000_000.0;
    let lonlats: Vec<String> = stops
        .iter()
        .map(|&(x, y)| {
            let c = offset(CENTER, x, y);
            format!(
                "{:.6},{:.6}",
                degrees(c.ilon - 180_000_000),
                degrees(c.ilat - 90_000_000)
            )
        })
        .collect();
    [
        ("lonlats", lonlats.join("|")),
        ("profile", "trekking".to_owned()),
        ("format", "geojson".to_owned()),
    ]
}

fn uri_with_format(stops: &[(i32, i32)], format: &str) -> String {
    let query: Vec<String> = params(stops)
        .iter()
        .map(|(key, value)| {
            let value = if *key == "format" {
                format
            } else {
                value.as_str()
            };
            format!("{key}={}", value.replace('|', "%7C"))
        })
        .collect();
    format!("/brouter?{}", query.join("&"))
}

/// The answer of an idle server without route cache in `format`, and how many tiles it read.
async fn fresh_format(stops: &[(i32, i32)], format: &str) -> (String, u64) {
    let map = Map::new();
    let (status, body) = within(
        "a fresh route",
        Server::new(&map, 1, 0, PATIENCE).get_format(stops, format),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (body, map.count())
}

/// The answer of an idle server without route cache, and how many tiles it read for it.
async fn fresh(stops: &[(i32, i32)]) -> (String, u64) {
    fresh_format(stops, "geojson").await
}

#[tokio::test]
async fn a_cached_route_needs_no_worker() {
    let map = Map::new();
    let server = Server::new(&map, 2, 16 << 20, Duration::from_secs(60));
    let first = server.ok(&LONG).await;
    server.all_workers_return().await;

    let _busy = Arc::clone(&server.workers).acquire_many_owned(2).await;
    assert_eq!(server.ok(&LONG).await, first);
}

#[tokio::test]
async fn short_routes_pass_while_long_ones_wait() {
    let (long_answer, _) = fresh(&LONG).await;
    let (short_answer, _) = fresh(&SHORT).await;
    let map = Map::new();
    // Without route cache, a request is in the queue after it was polled once.
    let server = Server::new(&map, 2, 0, Duration::from_secs(60));
    let busy = Arc::clone(&server.workers).acquire_many_owned(2).await;

    let mut long = pin!(server.get(&LONG));
    tokio::select! {
        biased;
        answer = &mut long => panic!("answered without a worker: {answer:?}"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(server.ok(&SHORT).await, short_answer);
    // Had the long route taken the express worker, the short one would have run after it.
    tokio::select! {
        biased;
        answer = &mut long => panic!("a long route used the express worker: {answer:?}"),
        () = std::future::ready(()) => {}
    }

    drop(busy);
    let (status, body) = within("the waiting route", long).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, long_answer);
}

#[tokio::test]
async fn a_route_over_the_time_limit_gives_408_and_frees_the_worker() {
    let (answer, _) = fresh(&LONG).await;
    let map = Map::new();
    let server = Server::new(&map, 1, 0, Duration::from_secs(3));
    map.hold_from(1);

    // The answer arrives although the search is still stuck in a tile read.
    let (status, body) = within("the time limit", server.get(&LONG)).await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");

    map.open();
    server.all_workers_return().await;
    assert_eq!(server.ok(&LONG).await, answer);
}

#[tokio::test]
async fn a_client_that_leaves_stops_the_search() {
    let (_, whole) = fresh(&TOUR).await;
    let map = Map::new();
    let server = Server::new(&map, 1, 0, Duration::from_secs(60));
    map.hold_from(whole / 4);

    let request = tokio::spawn(server.get(&TOUR));
    map.a_read_is_held().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    map.open();
    server.all_workers_return().await;

    let read = map.count();
    assert!(
        read < whole / 2,
        "read {read} of {whole} tiles although the client left at {}",
        whole / 4
    );
}

#[tokio::test]
async fn caches_save_map_reading() {
    let mut moved = TOUR;
    moved[3] = (80_000, 40_000);
    let (moved_answer, moved_whole) = fresh(&moved).await;
    let map = Map::new();
    let server = Server::new(&map, 1, 16 << 20, Duration::from_secs(60));
    let first = server.ok(&TOUR).await;

    let before = map.count();
    assert_eq!(server.ok(&TOUR).await, first);
    assert_eq!(
        map.count(),
        before,
        "the finished route was calculated again"
    );

    assert_eq!(server.ok(&moved).await, moved_answer);
    let read = map.count() - before;
    assert!(
        read * 2 < moved_whole,
        "moving the last stop read {read} tiles, calculating anew reads {moved_whole}"
    );
}

#[tokio::test]
async fn concurrent_identical_http_misses_coalesce_onto_one_worker() {
    let (geojson_answer, whole) = fresh_format(&LONG, "geojson").await;
    let (gpx_answer, _) = fresh_format(&LONG, "gpx").await;
    let map = Map::new();
    let server = Server::new(&map, 1, 16 << 20, Duration::from_secs(60));
    map.hold_from(1);

    // Start the leader and hold it inside the single worker's first tile read.
    let leader = tokio::spawn(server.get_format(&LONG, "geojson"));
    map.a_read_is_held().await;

    // Launch followers in both formats while the sole worker permit is held.
    let followers = [
        tokio::spawn(server.get_format(&LONG, "gpx")),
        tokio::spawn(server.get_format(&LONG, "geojson")),
        tokio::spawn(server.get_format(&LONG, "gpx")),
    ];
    tokio::time::sleep(Duration::from_millis(50)).await;
    map.open();

    let (status, body) = within("leader route", leader).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, geojson_answer);

    let expected = [gpx_answer.as_str(), geojson_answer.as_str(), gpx_answer.as_str()];
    for (handle, want) in followers.into_iter().zip(expected) {
        let (status, body) = within("coalesced follower route", handle).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, want);
    }

    assert_eq!(
        map.count(),
        whole,
        "expected all 4 concurrent HTTP requests to share one search"
    );
    server.all_workers_return().await;
}

#[tokio::test]
async fn a_broken_map_gives_500_and_leaves_no_trace() {
    let (answer, whole) = fresh(&TOUR).await;
    let map = Map::new();
    let server = Server::new(&map, 1, 16 << 20, Duration::from_secs(60));
    // While matching the stops, and in the middle of the search.
    for nth in [1, whole / 2] {
        map.fail_from(nth);
        let (status, body) = within("a broken map", server.get(&TOUR)).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "read {nth}: {body}"
        );
        server.all_workers_return().await;
    }
    map.open();
    assert_eq!(server.ok(&TOUR).await, answer);
}

#[test]
fn the_engine_time_limit_follows_the_given_clock() {
    let request = params(&LONG)
        .map(|(k, v)| (k.to_owned(), v))
        .into_iter()
        .collect();
    let mut parsed = parse_route_params(&request).unwrap();
    let profiles = common::new_profile_store(None);
    let profile = profiles
        .get_compiled(&parsed.profile, &parsed.profile_overrides)
        .unwrap();
    let source = Map::new() as Arc<dyn SegmentSource>;
    let engine = |step_ms: u64| {
        let now = AtomicU64::new(0);
        RoutingEngine::new(Arc::clone(&source), Arc::clone(&profile))
            .with_now_ms(Arc::new(move || now.fetch_add(step_ms, Ordering::Relaxed)))
    };

    // Each look at this clock is an hour later than the one before.
    parsed.request.timeout_ms = Some(60_000);
    let jumping = engine(3_600_000).route(&parsed.request).map(|_| "a route");
    assert!(
        matches!(jumping, Err(RoutingError::Timeout(60_000))),
        "{jumping:?}"
    );
    // A clock that stands still never runs out, however long the search really takes.
    parsed.request.timeout_ms = Some(0);
    engine(0).route(&parsed.request).unwrap();
}

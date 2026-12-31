//! Protects the routes themselves: speed and memory work must not change a single answer.
//!
//! See `docs/benchmarking.md`, section "Did my change break, slow down, or bloat anything?".

#[path = "../common/mod.rs"]
mod common;

mod cases;
mod expected;
mod java;
mod reference;
mod world;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use brouter_core::{NogoArea, OsmTrack, RouteOutput, RoutingEngine, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_server::ProfileStore;
use brouter_server::http::{AppState, build_router};
use brouter_server::params::parse_route_params;
use brouter_util::RawCoord;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use cases::{Case, Map};
use expected::{Answer, Expected, hash};
use reference::{Circle, Position, Search};
use world::{Rng, World};

type Files = Vec<(String, Vec<u8>)>;

struct Setup {
    world: World,
    cases: Vec<Case>,
    region: Files,
    dreieich: Files,
    fine_heights: Files,
    motorway: Files,
    roundabout: Files,
    lookups: Arc<LookupMetadata>,
    profiles: Arc<ProfileStore>,
}

fn setup() -> &'static Setup {
    static SETUP: OnceLock<Setup> = OnceLock::new();
    SETUP.get_or_init(|| {
        let lookups = Arc::new(
            LookupMetadata::from_file(common::profiles_dir().join("lookups.dat")).expect("lookups"),
        );
        let world = World::build(7);
        let tmp = common::temp_dir("routing_harness_dreieich");
        common::build_dreieich_segments(tmp.path());
        let mut dreieich: Files = std::fs::read_dir(tmp.path())
            .expect("read segments")
            .map(|entry| {
                let entry = entry.expect("read segments");
                let mut data = std::fs::read(entry.path()).expect("read segment");
                // The files end with their creation time (and checksums that do not cover it).
                let time = data.len() - 113;
                data[time..time + 8].fill(0);
                (entry.file_name().into_string().expect("file name"), data)
            })
            .collect();
        dreieich.sort();
        Setup {
            cases: cases::all(&world),
            region: world.encode(&lookups),
            motorway: World::motorway().encode(&lookups),
            roundabout: World::roundabout().encode(&lookups),
            fine_heights: world.encode_with_heights(&lookups, 1),
            dreieich,
            world,
            lookups,
            profiles: common::new_profile_store(None),
        }
    })
}

impl Setup {
    fn files(&self, map: Map) -> &Files {
        match map {
            Map::Region => &self.region,
            Map::Dreieich => &self.dreieich,
            Map::FineHeights => &self.fine_heights,
            Map::Motorway => &self.motorway,
            Map::Roundabout => &self.roundabout,
        }
    }
}

/// One map source per map.
struct Sources(HashMap<Map, Arc<dyn SegmentSource>>);

impl Sources {
    fn new(open: impl Fn(&str, &Files) -> Arc<dyn SegmentSource>) -> Self {
        Self(Map::ALL.map(|(name, map)| (map, open(name, setup().files(map)))).into())
    }

    fn in_memory() -> Self {
        Self::new(|_, files| Arc::new(world::memory_source(files)))
    }

    fn on_disk(cache_bytes: usize) -> (Self, common::TempDirGuard) {
        let tmp = common::temp_dir("routing_harness");
        let sources = Self::new(|name, files| {
            let dir = tmp.path().join(name);
            world::write_files(files, &dir);
            Arc::new(FileSegmentSource::new(dir).with_tile_cache_bytes(cache_bytes))
        });
        (sources, tmp)
    }

    fn get(&self, map: Map) -> &Arc<dyn SegmentSource> {
        &self.0[&map]
    }
}

fn run(case: &Case, sources: &Sources) -> Result<RouteOutput, String> {
    run_with(case, sources, |engine| engine)
}

fn run_with(
    case: &Case,
    sources: &Sources,
    configure: impl FnOnce(RoutingEngine) -> RoutingEngine,
) -> Result<RouteOutput, String> {
    let params: HashMap<String, String> = case.params.clone().into_iter().collect();
    let parsed = parse_route_params(&params).map_err(|e| e.to_string())?;
    let profile = setup()
        .profiles
        .get_compiled(&parsed.profile, &parsed.profile_overrides)
        .map_err(|e| e.to_string())?;
    configure(RoutingEngine::new(Arc::clone(sources.get(case.map)), profile))
        .route(&parsed.request)
        .map_err(|e| e.to_string())
}

fn answers<'a>(cases: impl Iterator<Item = &'a Case>, sources: &Sources) -> Vec<(String, Answer)> {
    cases.map(|c| (c.id.clone(), Answer::new(&run(c, sources)))).collect()
}

fn map_hashes() -> std::collections::BTreeMap<String, String> {
    Map::ALL
        .into_iter()
        .map(|(name, map)| {
            let all: Vec<u8> = setup().files(map).iter().flat_map(|(_, data)| data.clone()).collect();
            (name.to_owned(), hash(&all))
        })
        .collect()
}

#[test]
#[ignore = "rewrites fixtures/golden/routes.json; run it only to accept intended changes"]
fn accept_current_routes() {
    let routes = answers(setup().cases.iter(), &Sources::in_memory());
    Expected {
        maps: map_hashes(),
        routes: routes.into_iter().collect(),
    }
    .save();
}

/// Writes the maps and requests for `scripts/record_java_answers.py`.
#[test]
#[ignore = "used by scripts/record_java_answers.py"]
fn write_requests_for_java() {
    let dir = common::workspace_root().join("target/java-answers");
    let mut requests = String::new();
    for (name, map) in Map::ALL {
        world::write_files(setup().files(map), &dir.join(name));
        for case in setup().cases.iter().filter(|c| c.map == map) {
            requests.push_str(&format!("{name}\t{}\t{}\n", case.id, query(case)));
        }
    }
    std::fs::write(dir.join("requests.tsv"), requests).expect("write requests");
}

#[test]
fn the_test_maps_are_unchanged() {
    assert_eq!(
        Expected::load().maps,
        map_hashes(),
        "The test maps are encoded differently than before. Look at this before any changed \
         route: it comes from the map creator, the .rd5 encoder, or world.rs.\n{}",
        expected::HOW_TO_ACCEPT
    );
}

#[test]
fn the_file_covers_exactly_the_requests() {
    let ids: HashSet<&str> = setup().cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.len(), setup().cases.len(), "two requests share an id");
    let expected = Expected::load();
    let unused: Vec<_> = expected.routes.keys().filter(|id| !ids.contains(id.as_str())).collect();
    assert!(unused.is_empty(), "no longer requested: {unused:?}\n{}", expected::HOW_TO_ACCEPT);
}

/// Every request, split up so the parts run at the same time.
fn check_part(part: usize) {
    let part = setup().cases.iter().skip(part).step_by(4);
    Expected::load().check("maps in memory", &answers(part, &Sources::in_memory()));
}

#[test]
fn routes_are_as_expected_1_of_4() {
    check_part(0);
}

#[test]
fn routes_are_as_expected_2_of_4() {
    check_part(1);
}

#[test]
fn routes_are_as_expected_3_of_4() {
    check_part(2);
}

#[test]
fn routes_are_as_expected_4_of_4() {
    check_part(3);
}

#[test]
fn a_warm_or_tiny_tile_cache_changes_nothing() {
    let expected = Expected::load();
    // 64 KiB hold only a few tiles, so tiles are evicted and read again all the time.
    for (how, bytes, offset) in [("large tile cache", 64 << 20, 0), ("tiny tile cache", 64 << 10, 3)] {
        let (sources, _tmp) = Sources::on_disk(bytes);
        let some = || setup().cases.iter().skip(offset).step_by(7);
        expected.check(how, &answers(some(), &sources));
        expected.check(&format!("{how}, second run"), &answers(some(), &sources));
    }
}

#[test]
fn routing_at_the_same_time_changes_nothing() {
    let expected = Expected::load();
    let (sources, _tmp) = Sources::on_disk(1 << 20);
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let (expected, sources) = (&expected, &sources);
            scope.spawn(move || {
                // All workers run the same requests, each in its own order.
                let mut some: Vec<&Case> = setup().cases.iter().skip(5).step_by(11).collect();
                let mut rng = Rng::new(worker);
                for i in (1..some.len()).rev() {
                    some.swap(i, rng.index(i + 1));
                }
                expected.check("four at the same time", &answers(some.into_iter(), sources));
            });
        }
    });
}

/// With a free worker, the server searches two parts of a route at the same time. Whether that
/// happens there depends on timing, so here the second thread is always granted.
#[test]
fn a_helper_thread_changes_nothing() {
    let sources = Sources::in_memory();
    let granted = Arc::new(AtomicUsize::new(0));
    let some = setup().cases.iter().filter(|c| {
        ["tour/", "round_trip/", "place/", "avoid/tour", "fine_heights/"].iter().any(|p| c.id.starts_with(p))
    });
    let answers: Vec<_> = some
        .map(|case| {
            let granted = Arc::clone(&granted);
            let out = run_with(case, &sources, |engine| {
                engine.with_leg_helper(Arc::new(move || {
                    granted.fetch_add(1, Ordering::Relaxed);
                    Some(Box::new(()))
                }))
            });
            (case.id.clone(), Answer::new(&out))
        })
        .collect();
    Expected::load().check("with a helper thread", &answers);
    let granted = granted.load(Ordering::Relaxed);
    assert!(granted > 100, "the helper thread was used only {granted} times");
}

fn query(case: &Case) -> String {
    let encode = |text: &str| {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                    char::from(b).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let pairs: Vec<_> = case
        .params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect();
    format!("/brouter?{}", pairs.join("&"))
}

fn server(sources: &Sources, map: Map) -> axum::Router {
    build_router(AppState {
        segments: Arc::clone(sources.get(map)),
        profiles: Arc::clone(&setup().profiles),
        concurrency: Arc::new(Semaphore::new(2)),
        max_running_time: Duration::from_secs(60),
        route_cache_bytes: 64 << 20,
        use_rfc_mime_type: false,
        ui_dist_dir: None,
        mcp: None,
    })
}

/// The web page looks for the name of the missing file to explain what to do.
#[tokio::test]
async fn the_server_names_a_missing_map() {
    let app = server(&Sources::in_memory(), Map::Region);
    let case = setup().cases.iter().find(|c| c.id == "place/no_map/trekking").unwrap();
    let response = app
        .oneshot(Request::get(query(case)).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.starts_with("datafile ") && body.contains(".rd5 not found"), "{body}");
}

/// Over HTTP, requests share finished routes, single legs, and alternatives. The tours in the
/// list differ in one stop, and alternatives build on each other, so all three caches are used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_and_its_route_cache_change_nothing() {
    let expected = Expected::load();
    let (sources, _tmp) = Sources::on_disk(16 << 20);
    let servers = Map::ALL.map(|(_, map)| (map, server(&sources, map)));
    let cached = ["tour/", "alternative/", "avoid/polygon", "output/", "place/"];
    let some: Vec<&Case> = setup()
        .cases
        .iter()
        .enumerate()
        .filter(|(i, c)| i % 9 == 0 || cached.iter().any(|p| c.id.starts_with(p)))
        .map(|(_, c)| c)
        .collect();
    let mut wrong = Vec::new();
    for round in ["first request", "repeated request"] {
        for case in &some {
            let app = &servers.iter().find(|(map, _)| *map == case.map).unwrap().1;
            let request = Request::get(query(case)).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let ok = response.status().is_success();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let want = &expected.routes[&case.id];
            if ok != want.error.is_none() || (ok && hash(&body) != want.output) {
                wrong.push(format!("{} ({round})", case.id));
            }
        }
    }
    assert!(wrong.is_empty(), "the server answers differently than the engine: {wrong:#?}");
}

/// Consecutive route points must be neighbors on a road of the map.
#[test]
fn routes_follow_the_roads_of_the_map() {
    let world = &setup().world;
    let mut sections: HashSet<(u64, u64)> = HashSet::new();
    let mut corners: HashSet<u64> = HashSet::new();
    for e in &world.edges {
        let points = e.points(&world.nodes, false);
        corners.extend(points.iter().map(|c| c.pack_id()));
        for pair in points.windows(2) {
            let (a, b) = (pair[0].pack_id(), pair[1].pack_id());
            sections.extend([(a, b), (b, a)]);
        }
    }
    let sources = Sources::in_memory();
    let some = setup().cases.iter().filter(|c| c.map == Map::Region && c.follows_roads());
    let mut checked = 0;
    for case in some.step_by(5) {
        let Ok(out) = run(case, &sources) else {
            continue;
        };
        let track = out.track.expect("track");
        assert!(track.nodes.windows(2).all(|w| w[0].cost <= w[1].cost), "{}: cost sinks", case.id);
        for pair in track.nodes.windows(2) {
            let (a, b) = (pair[0].coord.pack_id(), pair[1].coord.pack_id());
            // Stops lie between two corners, so only full sections can be looked up.
            if corners.contains(&a) && corners.contains(&b) {
                assert!(a == b || sections.contains(&(a, b)), "{}: leaves the road", case.id);
                checked += 1;
            }
        }
    }
    assert!(checked > 1_000, "only {checked} sections checked");
}

/// Finds random positions in the middle of straight two-way roads that have no parallel road.
fn random_position(world: &World, rng: &mut Rng) -> Position {
    loop {
        let edge = rng.index(world.edges.len());
        let e = &world.edges[edge];
        let (a, b) = (world.nodes[e.from].coord, world.nodes[e.to].coord);
        let drivable = matches!(e.tag("highway"), Some("residential" | "unclassified" | "primary"));
        let single = world
            .edges
            .iter()
            .filter(|o| (o.from == e.from && o.to == e.to) || (o.from == e.to && o.to == e.from))
            .count()
            == 1;
        let reachable = (a.ilon - world::CENTER.ilon).abs() < world::MAIN_NETWORK
            && (a.ilon - world.islands[0].ilon).abs() > 6_000;
        if drivable && single && reachable && e.shape.is_empty() && !e.is_oneway() {
            let coord = RawCoord::new(a.ilon + (b.ilon - a.ilon) / 2, a.ilat + (b.ilat - a.ilat) / 2);
            return Position { edge, coord };
        }
    }
}

/// Compares route costs with an independent exhaustive search, which also finds mistakes that
/// were already there when the expected routes were recorded.
fn check_against_reference(seed: u64, trips: usize, overrides: &[(&str, &str)], areas: usize) {
    let s = setup();
    let source = Arc::clone(Sources::in_memory().get(Map::Region));
    check_region(&s.world, source, seed, trips, overrides, areas);
}

fn check_region(
    world: &World,
    source: Arc<dyn SegmentSource>,
    seed: u64,
    trips: usize,
    overrides: &[(&str, &str)],
    areas: usize,
) {
    let track_turn_cost = overrides
        .iter()
        .find(|(k, _)| *k == "track_turncost")
        .map_or(25.0, |(_, v)| v.parse().expect("number"));
    let overrides = overrides.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect();
    let profile = CompiledProfile::compile(
        "reference",
        reference::PROFILE,
        Arc::clone(&setup().lookups),
        &overrides,
        false,
    )
    .expect("compile reference profile");
    let engine = RoutingEngine::new(source, Arc::new(profile));
    let mut rng = Rng::new(seed);
    let mut found = 0;
    for trip in 0..trips {
        let stops = [random_position(world, &mut rng), random_position(world, &mut rng)];
        if stops[0].edge == stops[1].edge {
            continue;
        }
        let mut avoid = Vec::new();
        while avoid.len() < areas {
            let circle = Circle {
                center: random_position(world, &mut rng).coord,
                radius: f64::from(rng.range(100, 1_200)),
            };
            // The engine ignores areas around a stop, which is not what this test is about.
            if stops.iter().all(|p| circle.distance_to(p.coord, p.coord) > circle.radius + 900.0) {
                avoid.push(circle);
            }
        }
        let mut request = RoutingRequest::new(
            stops.iter().map(|p| WaypointInput::from_coord("stop", p.coord)).collect(),
        );
        request.skip_format = true;
        request.nogos = avoid
            .iter()
            .map(|c| NogoArea::circle("avoid", c.center, c.radius, None))
            .collect();
        let route = engine.route(&request).ok().and_then(|out| out.track);
        let mut placed = stops;
        if let Some(track) = &route {
            // Snapping may round a stop to the neighboring coordinate, about 10 cm away.
            placed[0].coord = track.nodes[0].coord;
            placed[1].coord = track.nodes[track.nodes.len() - 1].coord;
            // The engine moves a stop if its road is cut off, for example by bollards. Those
            // trips start somewhere else, so there is nothing to compare.
            let moved = |(a, b): (&Position, &Position)| {
                (a.coord.ilon - b.coord.ilon).abs() > 2 || (a.coord.ilat - b.coord.ilat).abs() > 2
            };
            if stops.iter().zip(&placed).any(moved) {
                continue;
            }
        }
        let best = Search::new(world, avoid, track_turn_cost).cheapest(placed[0], placed[1]);
        assert_eq!(
            route.as_ref().map(|t| i64::from(t.cost)),
            best,
            "trip {trip} from {:?} to {:?}: engine (left) and reference search (right) disagree",
            stops[0].coord,
            stops[1].coord
        );
        found += usize::from(best.is_some());
    }
    assert!(found * 10 >= trips * 8, "only {found} of {trips} trips have a route");
}

#[test]
fn routes_are_the_cheapest_possible() {
    check_against_reference(1, 400, &[], 0);
}

#[test]
fn routes_are_the_cheapest_possible_without_a_first_pass() {
    check_against_reference(2, 150, &[("pass1coefficient", "-1")], 0);
}

#[test]
fn routes_are_the_cheapest_possible_when_searching_backwards() {
    // Backwards, a turn is charged at the rate of the road being left, so the rates must match.
    check_against_reference(3, 150, &[("inverseRouting", "1"), ("track_turncost", "70")], 0);
}

#[test]
fn routes_are_the_cheapest_possible_around_avoided_areas() {
    check_against_reference(4, 100, &[], 5);
    check_against_reference(5, 100, &[], 25);
}

/// The other tests know a single region. A mistake may need an arrangement of roads it lacks.
#[test]
fn routes_are_the_cheapest_possible_in_other_regions() {
    std::thread::scope(|scope| {
        for seed in 100..104 {
            scope.spawn(move || {
                let world = World::build(seed);
                let source = Arc::new(world::memory_source(&world.encode(&setup().lookups)));
                check_region(&world, source, seed, 60, &[], (seed % 2) as usize * 5);
            });
        }
    });
}

/// Changes to a request that must not change the route, although each takes a different way
/// through the code.
#[test]
fn unrelated_settings_change_nothing() {
    let far_away = |count: i32| {
        let areas = (0..count).map(|i| {
            let center = world::offset(world::CENTER, 1_000_000 + 9_000 * i, 1_000_000);
            format!("{},300", cases::lonlat(center))
        });
        areas.collect::<Vec<_>>().join("|")
    };
    let sources = Sources::in_memory();
    let some = setup().cases.iter().filter(|c| {
        ["profile/", "tour/", "speed_profile/"].iter().any(|p| c.id.starts_with(p))
    });
    for case in some.step_by(5) {
        let expected = Answer::new(&run(case, &sources));
        // More than eight areas switch to another way of finding them.
        for (key, value, same_text) in [
            ("nogos", far_away(1), true),
            ("nogos", far_away(20), true),
            ("timode", "5".to_owned(), false),
            ("format", "gpx".to_owned(), false),
            ("profile:showSpeedProfile", "1".to_owned(), false),
        ] {
            let mut changed = case.clone();
            changed.params.insert(key.to_owned(), value);
            let mut answer = Answer::new(&run(&changed, &sources));
            if !same_text {
                answer.output.clone_from(&expected.output);
            }
            assert_eq!(answer, expected, "{} with another {key}", case.id);
        }
    }
}

#[test]
fn a_misplaced_stop_only_shortens_the_route() {
    let coords = |track: &OsmTrack| track.nodes.iter().map(|n| n.coord).collect::<Vec<_>>();
    let sources = Sources::in_memory();
    let mut left_out = 0;
    for case in setup().cases.iter().filter(|c| c.id.starts_with("misplaced/")) {
        let mut plain = case.clone();
        plain.params.remove("profile:correctMisplacedViaPoints");
        let [ours, plain] = [case, &plain].map(|c| run(c, &sources).unwrap().track.unwrap());
        let id = &case.id;
        let stops: Vec<_> =
            ours.matched_waypoints.iter().filter(|w| w.corrected_point.is_some()).collect();
        if stops.is_empty() {
            assert_eq!(coords(&ours), coords(&plain), "{id}");
            continue;
        }
        left_out += 1;
        assert!(ours.distance < plain.distance && ours.cost <= plain.cost, "{id} is not shorter");
        assert!(ours.total_seconds() <= plain.total_seconds(), "{id} is slower");
        let ends = |track: &OsmTrack| [track.nodes[0].coord, track.nodes.last().unwrap().coord];
        for (a, b) in ends(&ours).into_iter().zip(ends(&plain)) {
            let apart = (a.ilon - b.ilon).abs().max((a.ilat - b.ilat).abs());
            assert!(apart <= 25, "{id} starts or ends somewhere else");
        }
        for stop in stops {
            assert_eq!(stop.corrected_point, Some(ours.nodes[stop.index_in_track].coord), "{id}");
        }
        // Only a roundabout may add points, where it leads past the road to the stop.
        let known: HashSet<_> = coords(&plain).into_iter().collect();
        let added = coords(&ours).iter().filter(|&c| !known.contains(c)).count();
        assert!(added <= usize::from(case.map == Map::Roundabout), "{id} adds {added} points");
        assert!(ours.nodes.windows(2).all(|w| w[0].cost <= w[1].cost), "{id}: the cost drops");
    }
    assert!(left_out >= 30, "only {left_out} stops were left out");
}

#[test]
fn leaving_out_a_stop_keeps_the_ones_before_it() {
    let sources = Sources::in_memory();
    let mut cut_off = 0;
    let trips = |c: &&Case| c.id.starts_with("misplaced/") && c.map == Map::Region;
    for case in setup().cases.iter().filter(trips) {
        let [start, end, beside, _] =
            case.param("lonlats").unwrap().split('|').collect::<Vec<_>>()[..] else { panic!() };
        let route = |params: &[(&str, &str)]| {
            let mut case = case.clone();
            case.params.insert("profile:correctMisplacedViaPointsDistance".into(), "0".into());
            case.params.extend(params.iter().map(|&(key, value)| (key.to_owned(), value.to_owned())));
            run(&case, &sources).unwrap().track.unwrap()
        };
        // The stop to keep is the last corner on the way to the one that may be left out.
        let way = route(&[("lonlats", &format!("{start}|{beside}"))]).nodes;
        let Some(corner) = way.len().checked_sub(2).filter(|&i| i > 0) else { continue };
        let keep = cases::lonlat(way[corner].coord);
        let stops = ("lonlats", &*format!("{start}|{keep}|{beside}|{end}"));
        let meeting = ("lonlats", &*format!("{start}|{keep},m|{beside}|{end}"));
        let place = ("pois", &*format!("{keep},Shop"));

        cut_off += usize::from(route(&[stops]).matched_waypoints[1].corrected_point.is_some());
        for wanted in [vec![meeting], vec![stops, place], vec![stops, ("straight", "0")]] {
            let track = route(&wanted);
            let stop = &track.matched_waypoints[1];
            assert_eq!(stop.corrected_point, None, "{} leaves out the stop {wanted:?}", case.id);
            let (at, passed) = (stop.crosspoint.unwrap(), track.nodes[stop.index_in_track].coord);
            let apart = (at.ilon - passed.ilon).abs().max((at.ilat - passed.ilat).abs());
            assert!(apart <= 25, "{} misses the stop {wanted:?}", case.id);
        }
    }
    assert!(cut_off >= 10, "without a reason to keep it, only {cut_off} stops were cut off");
}

#[test]
fn stops_on_a_road_that_is_cut_off_move_to_where_the_route_leaves_it() {
    let sources = Sources::in_memory();
    let id = "misplaced/lanes/north/car-vario";
    let mut case = setup().cases.iter().find(|c| c.id == id).unwrap().clone();
    // The first via is where the lanes of the road to the south join, the second is further on.
    let stops = [(-3_000, 0), (20, -600), (0, -1_400), (0, 2_500)]
        .map(|(x, y)| cases::lonlat(world::offset(world::CENTER, x, y)));
    case.params.insert("lonlats".to_owned(), stops.join("|"));
    let track = run(&case, &sources).unwrap().track.unwrap();
    let [_, first, second, _] = &track.matched_waypoints[..] else { panic!() };
    assert!(first.index_in_track < second.index_in_track, "the route goes on in the roundabout");
    for stop in [first, second] {
        assert_eq!(stop.corrected_point, Some(track.nodes[stop.index_in_track].coord), "{}", stop.name);
    }
}

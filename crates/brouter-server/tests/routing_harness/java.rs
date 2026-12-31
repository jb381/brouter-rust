//! Compares routes with the answers of the original BRouter 1.7.10, written in Java.
//!
//! `scripts/record_java_answers.py` stores its answers in `fixtures/golden/java.json`, so this
//! test needs no Java. Both are not identical, for known reasons:
//!
//! * Java can miss a road close to a stop if a border between map tiles lies in between.
//! * An avoided area that only costs extra counts once per road section in Java, while here
//!   overlapping areas and sections add up.
//! * Straight legs have a different speed, and round trips a different shape.
//! * Interpolated heights are cut off to 25 cm in Java and rounded here. That changes the cost
//!   of a climb a little.
//! * At the end of a route, Java takes the height of the next junction. The same happens at the
//!   start if the search runs backwards or the stop is exactly at a corner. That changes time
//!   and energy.
//! * Where a route comes past the same junction twice, Java mixes up the roads of both visits. So
//!   its turn instructions there can be wrong. It gives none at all for inverse routing.
//! * Where a misplaced stop is left out, Java gets cost, time and the turn wrong. Sometimes it
//!   leaves a rest of the way there, or ends before the destination.
//!
//! So this checks what must hold anyway: our route is never worse, and where both take the same
//! path, the numbers and the turn instructions agree.

use std::collections::{BTreeMap, BTreeSet};

use brouter_util::RawCoord;
use serde::Deserialize;

use super::{Case, Sources, expected, run, setup};
use crate::common;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Answer {
    Route(Route),
    Error {
        #[allow(dead_code)]
        error: String,
    },
}

#[derive(Debug, Deserialize)]
struct Route {
    distance: i64,
    cost: i64,
    seconds: i64,
    energy: i64,
    points: usize,
    path: String,
    /// The point of the route closest to each stop.
    stops: Vec<(i32, i32)>,
    /// `<index of the point>:<command>:<roundabout exit>`, separated by spaces.
    hints: String,
}

/// Cases and points where Java lists a side road twice, with two different angles, or roads as
/// seen from a way that it does not take.
const JAVA_COUNTS_ROADS_WRONG: [(&str, usize); 3] = [
    ("profile/vibepacking/2", 92),
    ("misplaced/car-vario/5", 64),
    ("misplaced/hiking-mountain/5", 36),
];

fn meters(a: RawCoord, b: RawCoord) -> f64 {
    let scale = (f64::from(a.ilat - 90_000_000) / 1e6).to_radians().cos();
    0.1113 * (f64::from(a.ilon - b.ilon) * scale).hypot(f64::from(a.ilat - b.ilat))
}

/// Reads the stops back from the request, because its text has fewer digits than the case.
fn stops(case: &Case) -> Vec<RawCoord> {
    let raw = |text: &str, offset: f64| ((text.parse::<f64>().unwrap() + offset) * 1e6).round() as i32;
    case.param("lonlats")
        .unwrap()
        .split('|')
        .map(|stop| {
            let mut parts = stop.split(',');
            RawCoord::new(raw(parts.next().unwrap(), 180.0), raw(parts.next().unwrap(), 90.0))
        })
        .collect()
}

#[test]
fn the_original_brouter_is_never_better() {
    let path = common::workspace_root().join("fixtures/golden/java.json");
    let text = std::fs::read_to_string(path).expect("read fixtures/golden/java.json");
    let java: BTreeMap<String, Answer> = serde_json::from_str(&text).expect("parse java.json");
    let sources = Sources::in_memory();
    let mut wrong = Vec::new();
    let (mut compared, mut same_path, mut same_hints) = (0, 0, 0);
    for case in &setup().cases {
        let Some(Answer::Route(java)) = java.get(&case.id) else {
            continue;
        };
        let mut check = |ok: bool, what: String| {
            if !ok {
                wrong.push(format!("{}: {what}", case.id));
            }
        };
        let track = match run(case, &sources) {
            Ok(out) => out.track,
            Err(e) => {
                check(false, format!("Java finds a route, we do not: {e}"));
                continue;
            }
        };
        let Some(track) = track else {
            continue;
        };
        if !case.follows_roads() || case.id.starts_with("round_trip/") {
            continue;
        }
        compared += 1;
        let leaves_out_stops = case.id.starts_with("misplaced/");
        let soft_areas = ["costly", "many", "large_and_small"].iter().any(|k| case.id.contains(k));
        let mut same_stops = true;
        for (stop, &(ilon, ilat)) in stops(case).into_iter().zip(&java.stops) {
            let ours = track.nodes.iter().map(|n| meters(stop, n.coord)).fold(f64::MAX, f64::min);
            let theirs = meters(stop, RawCoord::new(ilon, ilat));
            check(
                soft_areas || leaves_out_stops || ours <= theirs + 1.0,
                format!("a stop is {ours:.0} m away from the route, in Java {theirs:.0} m"),
            );
            same_stops &= (ours - theirs).abs() <= 1.0;
        }
        let left_out: Vec<usize> = track
            .matched_waypoints
            .iter()
            .filter(|stop| stop.corrected_point.is_some())
            .map(|stop| stop.index_in_track)
            .collect();
        same_stops &= left_out.is_empty();
        let cost = i64::from(track.cost);
        if same_stops && !soft_areas {
            // Alternatives avoid the route before them, so they inherit its small differences.
            let percent = if case.param("alternativeidx").is_some() { 3 } else { 1 };
            check(
                // One step of 25 cm in the heights can be all of a short climb.
                cost <= java.cost + java.cost * percent / 100 + 20,
                format!("costs {cost}, in Java {}", java.cost),
            );
        }
        let coords: Vec<u8> =
            track.nodes.iter().flat_map(|n| n.coord.pack_id().to_be_bytes()).collect();
        if expected::hash(&coords) != java.path {
            continue;
        }
        same_path += 1;
        // Within one road, the wrong height at the end decides everything.
        let short = case.id.contains("/same_road");
        let wrong_start = case.param("profile:inverseRouting").is_some()
            || case.id.starts_with("far_away/one/150000/");
        let inexact = |part: i64| if wrong_start { 8 } else { part };
        let energy = i64::from(track.energy);
        let seconds = i64::from(track.total_seconds());
        for (name, ours, theirs, allowed) in [
            ("distance", i64::from(track.distance), java.distance, 0),
            ("points", track.nodes.len() as i64, java.points as i64, 0),
            ("seconds", seconds, java.seconds, 3 + java.seconds * inexact(1) / 100),
            ("energy", energy, java.energy, java.energy * inexact(2) / 100 + if short { 30_000 } else { 500 }),
        ] {
            // The legs are so short that the wrong heights at their ends are too important.
            let comparable = !leaves_out_stops || allowed == 0;
            check(!comparable || (ours - theirs).abs() <= allowed, format!("{name} {ours}, in Java {theirs}"));
        }
        if case.param("profile:inverseRouting").is_some() {
            continue; // Java gives no turn instructions then.
        }
        // At a point where the route turns around, it comes to both neighbors twice.
        let twice = |index: usize| {
            let at = |i: usize| track.nodes.get(i).map(|n| n.coord);
            let turns_around = index > 0 && at(index - 1) == at(index + 1);
            turns_around || track.nodes.iter().filter(|n| Some(n.coord) == at(index)).count() > 1
        };
        let java_hints: BTreeSet<(usize, u8, i32)> = java
            .hints
            .split_whitespace()
            .map(|hint| {
                let mut parts = hint.split(':');
                let index = parts.next().unwrap().parse().unwrap();
                let cmd = parts.next().unwrap().parse().unwrap();
                (index, cmd, parts.next().unwrap().parse().unwrap())
            })
            .collect();
        let our_hints: BTreeSet<(usize, u8, i32)> = track
            .voice_hints
            .iter()
            .flat_map(|v| v.list.iter().map(|h| (h, h.cmd.written_for(v.turn_instruction_mode))))
            .map(|(h, cmd)| (h.index_in_track, cmd.json_index(), h.roundabout_exit))
            .collect();
        same_hints += java_hints.intersection(&our_hints).count();
        for hint in java_hints.symmetric_difference(&our_hints) {
            let known = JAVA_COUNTS_ROADS_WRONG.contains(&(case.id.as_str(), hint.0));
            let whose = if java_hints.contains(hint) { "Java" } else { "our answer" };
            let excused = known || twice(hint.0) || left_out.contains(&hint.0);
            check(excused, format!("turn instruction {hint:?} is only in {whose}"));
        }
    }
    assert!(wrong.is_empty(), "{} differences:\n  {}", wrong.len(), wrong.join("\n  "));
    // Raise these if we get closer to the original.
    assert!(same_path >= 420, "only {same_path} of {compared} routes take the same path as in Java");
    assert!(same_hints >= 12_600, "only {same_hints} turn instructions are the same as in Java");
}

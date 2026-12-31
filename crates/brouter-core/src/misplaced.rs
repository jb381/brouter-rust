//! Removes the way to a stop and back that a slightly misplaced via point causes.
//!
//! Does the same as `snapPathConnection` and `snapRoundaboutConnection` in Java, for profiles
//! with `correctMisplacedViaPoints`. Instead of turning back at a stop in a side road, the route
//! then passes that road.

use brouter_util::calc_angle;

use crate::track::{Detours, MessageData, OsmTrack, PathElement};

/// The lanes to and from a roundabout are at most this far apart, in meters.
const MAX_LANE_GAP: i32 = 50;
/// They join at most this far away from it, in meters.
const MAX_LANE_LENGTH: i32 = 100;

/// Where to cut the way to a stop, and the way on from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cut {
    /// Index of the last point to keep on the way to the stop.
    pub(crate) to: usize,
    /// Index of the first point to keep on the way on.
    pub(crate) from: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shortcut {
    /// Both points are at the same place.
    Joined(Cut),
    /// The points are on the same roundabout, which leads from one to the other.
    AlongRoundabout(Cut),
}

fn on_roundabout(node: &PathElement) -> bool {
    node.message.as_ref().is_some_and(MessageData::is_roundabout)
}

fn same_place(a: &PathElement, b: &PathElement) -> bool {
    a.calc_distance(b) == 1
}

/// Follows a way from `at` for as long as `goes_on`. Returns the last point and the length.
fn follow(
    nodes: &[PathElement],
    points: impl Iterator<Item = usize>,
    at: usize,
    goes_on: impl Fn(usize) -> bool,
) -> (usize, i32) {
    let (mut last, mut length) = (at, 0);
    for i in points.take_while(|&i| goes_on(i)) {
        length += nodes[last].calc_distance(&nodes[i]);
        last = i;
    }
    (last, length)
}

/// Finds out how far the route goes back the same way after a stop. `to_stop` ends there and
/// `onward` starts there. A stop further away than `max_distance` is no mistake; 0 is no limit.
pub(crate) fn find_shortcut(
    to_stop: &[PathElement],
    onward: &[PathElement],
    max_distance: f64,
) -> Option<Shortcut> {
    let mut cut = Cut { to: to_stop.len().checked_sub(1)?, from: 0 };
    let mut length = 0;
    let mut gap = None;
    loop {
        // The same road back.
        while cut.to > 0
            && let Some(next) = onward.get(cut.from + 1)
            && same_place(&to_stop[cut.to - 1], next)
        {
            length += onward[cut.from].calc_distance(next);
            cut = Cut { to: cut.to - 1, from: cut.from + 1 };
        }
        let Some((lanes, to_ring)) = roundabout_lanes(to_stop, onward, cut) else {
            break;
        };
        // A roundabout leads around, so the way back may pass the place where it was entered.
        let (enter, _) = follow(to_stop, (0..lanes.to).rev(), lanes.to, |i| on_roundabout(&to_stop[i + 1]));
        let on_ring = lanes.from..onward.len();
        let (leave, _) = follow(onward, on_ring.skip(1), lanes.from, |i| on_roundabout(&onward[i]));
        let passed = (enter..=lanes.to).find_map(|to| {
            let from = (lanes.from..=leave).rev().find(|&i| same_place(&to_stop[to], &onward[i]))?;
            Some(Cut { to, from })
        });
        let Some(passed) = passed else {
            length += to_ring;
            gap = Some(lanes);
            break;
        };
        if passed == cut {
            break;
        }
        length += follow(onward, cut.from + 1..=passed.from, cut.from, |_| true).1;
        cut = passed;
    }

    let shortcut = match gap {
        Some(cut) => Shortcut::AlongRoundabout(cut),
        None if cut.from > 0 => Shortcut::Joined(cut),
        None => return None,
    };
    let (Shortcut::Joined(end) | Shortcut::AlongRoundabout(end)) = shortcut;
    // A trip to the stop and back to the start is what was asked for.
    let goes_elsewhere = end.to > 0 || end.from + 1 < onward.len();
    let near = max_distance <= 0.0 || f64::from(length) <= max_distance;
    (goes_elsewhere && near).then_some(shortcut)
}

/// If the route comes from a roundabout and goes back to the same one, returns where it leaves
/// and enters it, and the distance from there to `cut`. Often both have their own lane.
fn roundabout_lanes(to_stop: &[PathElement], onward: &[PathElement], cut: Cut) -> Option<(Cut, i32)> {
    let (to, length_to) = follow(to_stop, (0..cut.to).rev(), cut.to, |i| !on_roundabout(&to_stop[i + 1]));
    let after = cut.from + 1..onward.len();
    let (from, length_from) = follow(onward, after, cut.from, |i| !on_roundabout(&onward[i]));
    let reached = to > 0 && from + 1 < onward.len();
    let close = length_to <= MAX_LANE_LENGTH
        && length_from <= MAX_LANE_LENGTH
        && to_stop[to].calc_distance(&onward[from]) <= MAX_LANE_GAP;
    (reached && close).then_some((Cut { to, from }, length_from))
}

/// Shortens both ways so that they meet at the place where they are cut.
pub(crate) fn join(to_stop: &mut OsmTrack, onward: &mut OsmTrack, cut: Cut) {
    // Seen from the road that leads here, the side road is now one of those the route passes by.
    let mut ways: Vec<MessageData> =
        to_stop.detours.iter().filter(|d| d.node == cut.to).flat_map(|d| d.ways.clone()).collect();
    ways.extend(to_stop.nodes.get(cut.to + 1).and_then(|n| n.message.clone()));
    if let Some(next) = onward.nodes.get(cut.from + 1)
        && cut.to > 0
    {
        let [a, b, c] =
            [&to_stop.nodes[cut.to - 1], &to_stop.nodes[cut.to], next].map(|node| node.coord);
        let taken = calc_angle(a.ilon, a.ilat, b.ilon, b.ilat, c.ilon, c.ilat).angle_deg as f32;
        ways.retain(|way| (way.turnangle - taken).abs() > 1.0);
    }

    cut_end(to_stop, cut.to);
    to_stop.detours.retain(|d| d.node < cut.to);
    if !ways.is_empty() {
        to_stop.detours.push(Detours { node: cut.to, ways });
    }
    cut_start(onward, cut.from);
    onward.detours.retain(|d| d.node > 0);
}

/// Cuts the piece of a roundabout between two places out of a way that leads over both.
pub(crate) fn roundabout_piece(mut way: OsmTrack, ends: [&PathElement; 2]) -> Option<OsmTrack> {
    let first = way.nodes.iter().position(|n| same_place(n, ends[0]))?;
    let last = way.nodes.iter().rposition(|n| same_place(n, ends[1]))?;
    if first >= last || !way.nodes[first + 1..=last].iter().all(on_roundabout) {
        return None;
    }
    cut_end(&mut way, last);
    cut_start(&mut way, first);
    Some(way)
}

/// Drops everything after the point `last`.
pub(crate) fn cut_end(track: &mut OsmTrack, last: usize) {
    track.nodes.truncate(last + 1);
    track.detours.retain(|d| d.node <= last);
    track.cost = track.nodes.last().map_or(0, |n| n.cost);
}

/// Drops everything before the point `first`, which becomes the start with cost and time 0.
pub(crate) fn cut_start(track: &mut OsmTrack, first: usize) {
    let start = &track.nodes[first];
    let (cost, time, energy) = (start.cost, start.time(), start.energy());
    track.nodes.drain(..first);
    for node in &mut track.nodes {
        node.cost -= cost;
        if let Some(message) = node.message.as_mut() {
            message.time -= time;
            message.energy -= energy;
        }
    }
    track.detours.retain(|d| d.node >= first);
    for detours in &mut track.detours {
        detours.node -= first;
    }
    track.cost = track.nodes.last().map_or(0, |n| n.cost);
}

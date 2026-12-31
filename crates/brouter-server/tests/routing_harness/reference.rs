//! A second, deliberately simple route search to compare the engine with.
//!
//! It works on the [`World`] model instead of `.rd5` data, evaluates roads with a Rust `match`
//! instead of a compiled profile, and has no heuristics: plain Dijkstra over "arrived over this
//! road in this direction" states. It shares only the table of meters per degree with the engine.
//!
//! [`PROFILE`] and [`Rules`] describe the same costs. Elevation costs are left out on purpose:
//! there the engine keeps upstream's approximation, so its result is not always the optimum.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use brouter_util::{RawCoord, lon_lat_to_meter_scales};

use crate::world::{Edge, World};

pub const PROFILE: &str = "\
---context:global
assign validForCars = true
assign considerTurnRestrictions = true
assign pass1coefficient = 1.5
assign pass2coefficient = 0
assign inverseRouting = false
assign turnInstructionMode = 0
assign track_turncost = 25
---context:way
assign wrongway = and reversedirection=yes or oneway=yes junction=roundabout
assign costfactor =
  if wrongway then 10000
  else if highway=motorway then 1.0
  else if highway=primary then 1.15
  else if highway=secondary then 1.3
  else if highway=tertiary|unclassified then 1.45
  else if highway=residential|living_street|service then 1.7
  else if highway=track then 2.6
  else if route=ferry then 5
  else 10000
assign turncost = if highway=track then track_turncost else 70
assign initialclassifier = if highway=track then 2 else 1
assign initialcost = if highway=track then 180 else 40
assign uphillcutoff = 1000
assign downhillcutoff = 1000
---context:node
assign initialcost =
  if barrier=bollard then 1000000
  else if barrier=gate then 300
  else if highway=traffic_signals then 45
  else 0
";

struct Road {
    factor: f32,
    turn_cost: f32,
    kind: u8,
    start_cost: i64,
}

/// The cost of a road, or `None` where driving is not allowed.
fn road(e: &Edge, reverse: bool, track_turn_cost: f32) -> Option<Road> {
    if reverse && e.is_oneway() {
        return None;
    }
    let factor = match (e.tag("highway"), e.tag("route")) {
        (Some("motorway"), _) => 1.0,
        (Some("primary"), _) => 1.15,
        (Some("secondary"), _) => 1.3,
        (Some("tertiary" | "unclassified"), _) => 1.45,
        (Some("residential" | "living_street" | "service"), _) => 1.7,
        (Some("track"), _) => 2.6,
        (_, Some("ferry")) => 5.0,
        _ => return None,
    };
    let track = e.tag("highway") == Some("track");
    Some(Road {
        factor,
        turn_cost: if track { track_turn_cost } else { 70.0 },
        kind: if track { 2 } else { 1 },
        start_cost: if track { 180 } else { 40 },
    })
}

/// A circle that must not be entered.
#[derive(Debug, Clone, Copy)]
pub struct Circle {
    pub center: RawCoord,
    pub radius: f64,
}

impl Circle {
    /// Distance from the center to the segment `a`-`b`, in meters.
    pub fn distance_to(&self, a: RawCoord, b: RawCoord) -> f64 {
        let [kx, ky] = lon_lat_to_meter_scales(self.center.ilat);
        let flat = |c: RawCoord| {
            (
                f64::from(c.ilon - self.center.ilon) * kx,
                f64::from(c.ilat - self.center.ilat) * ky,
            )
        };
        let ((ax, ay), (bx, by)) = (flat(a), flat(b));
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = dx * dx + dy * dy;
        let t = if len2 == 0.0 {
            0.0
        } else {
            (-(ax * dx + ay * dy) / len2).clamp(0.0, 1.0)
        };
        (ax + t * dx).hypot(ay + t * dy)
    }
}

/// A position on the straight road `edge`.
#[derive(Debug, Clone, Copy)]
pub struct Position {
    pub edge: usize,
    pub coord: RawCoord,
}

/// Whole meters between two points of the road section `a`-`b`.
fn meters(from: RawCoord, to: RawCoord, (a, b): (RawCoord, RawCoord)) -> f32 {
    let [kx, ky] = lon_lat_to_meter_scales((a.ilat + b.ilat) / 2);
    let x = f64::from(to.ilon - from.ilon) * kx;
    let y = f64::from(to.ilat - from.ilat) * ky;
    (x * x + y * y).sqrt().round().max(1.0) as f32
}

/// Cosine of the turn at `b` when coming from `a` and going to `c`.
fn turn_cosine(a: RawCoord, b: RawCoord, c: RawCoord) -> f64 {
    let [kx, ky] = lon_lat_to_meter_scales(b.ilat);
    let (x1, y1) = (f64::from(b.ilon - a.ilon) * kx, f64::from(b.ilat - a.ilat) * ky);
    let (x2, y2) = (f64::from(c.ilon - b.ilon) * kx, f64::from(c.ilat - b.ilat) * ky);
    let lengths = ((x1 * x1 + y1 * y1) * (x2 * x2 + y2 * y2)).sqrt();
    if lengths == 0.0 { 1.0 } else { (y1 * y2 + x1 * x2) / lengths }
}

pub struct Search<'a> {
    world: &'a World,
    ends: Vec<Vec<(usize, bool)>>,
    avoid: Vec<Circle>,
    track_turn_cost: f32,
}

impl<'a> Search<'a> {
    pub fn new(world: &'a World, avoid: Vec<Circle>, track_turn_cost: f32) -> Self {
        Self {
            world,
            ends: world.edge_ends(),
            avoid,
            track_turn_cost,
        }
    }

    fn is_avoided(&self, a: RawCoord, b: RawCoord) -> bool {
        self.avoid.iter().any(|c| c.distance_to(a, b) < c.radius)
    }

    /// Cost of driving along `points`, coming from `before`, up to `stop` on the only section
    /// or to the end. Turns are measured along whole sections, also at a stop.
    fn drive(
        &self,
        road: &Road,
        mut before: RawCoord,
        points: &[RawCoord],
        stop: Option<RawCoord>,
    ) -> Option<i64> {
        let mut cost = 0;
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let to = stop.unwrap_or(b);
            if self.is_avoided(a, to) {
                return None;
            }
            let turn = (1.0 - turn_cosine(before, a, b)) * f64::from(road.turn_cost) + 0.2;
            cost += turn as i64 + (meters(a, to, (a, b)) * road.factor + 0.5) as i64;
            before = a;
        }
        Some(cost)
    }

    fn node_cost(&self, node: usize) -> Option<i64> {
        let tags = &self.world.nodes[node].tags;
        let has = |k: &str, v: &str| tags.contains(&(k, v));
        match () {
            () if has("barrier", "bollard") => None,
            () if has("barrier", "gate") => Some(300),
            () if has("highway", "traffic_signals") => Some(45),
            () => Some(0),
        }
    }

    pub fn may_turn(&self, via: usize, from: RawCoord, to: RawCoord) -> bool {
        let mut rules = self
            .world
            .restrictions
            .iter()
            .filter(|r| r.via == via && r.exceptions & 2 == 0 && r.from == from)
            .peekable();
        if rules.peek().is_none() {
            return true;
        }
        let rules: Vec<_> = rules.collect();
        if rules.iter().any(|r| r.only) {
            rules.iter().any(|r| r.only && r.to == to)
        } else {
            rules.iter().all(|r| r.to != to)
        }
    }

    /// Cost of the cheapest route, or `None` if there is none.
    pub fn cheapest(&self, start: Position, end: Position) -> Option<i64> {
        let edges = &self.world.edges;
        let nodes = &self.world.nodes;
        // State: road and direction, so the last shape point follows from the state.
        let mut best = vec![i64::MAX; edges.len() * 2];
        let mut queue = BinaryHeap::new();
        for reverse in [false, true] {
            let e = &edges[start.edge];
            let (from, to) = if reverse { (e.to, e.from) } else { (e.from, e.to) };
            let (a, b) = (nodes[from].coord, nodes[to].coord);
            if let Some(road) = road(e, reverse, self.track_turn_cost)
                && !self.is_avoided(start.coord, b)
                && let Some(at_node) = self.node_cost(to)
            {
                let drive = (meters(start.coord, b, (a, b)) * road.factor + 0.5) as i64;
                let id = start.edge * 2 + usize::from(reverse);
                best[id] = drive + at_node;
                queue.push(Reverse((best[id], id)));
            }
        }
        let mut result: Option<i64> = None;
        while let Some(Reverse((cost, state))) = queue.pop() {
            if result.is_some_and(|r| r <= cost) {
                break;
            }
            if best[state] < cost {
                continue;
            }
            let (edge, reverse) = (state / 2, state % 2 == 1);
            let e = &edges[edge];
            let (source, node) = if reverse { (e.to, e.from) } else { (e.from, e.to) };
            let points = e.points(nodes, reverse);
            let before = points[points.len() - 2];
            let kind = road(e, reverse, self.track_turn_cost)
                .expect("reached over an allowed road")
                .kind;
            for &(next, next_reverse) in &self.ends[node] {
                let n = &edges[next];
                let target = if next_reverse { n.from } else { n.to };
                // No U-turns: never directly back to the junction just left.
                if target == source {
                    continue;
                }
                let Some(road) = road(n, next_reverse, self.track_turn_cost) else {
                    continue;
                };
                let points = n.points(nodes, next_reverse);
                if !self.may_turn(node, before, points[1]) {
                    continue;
                }
                let arrives = next == end.edge;
                let stop = arrives.then_some(end.coord);
                let Some(drive) = self.drive(&road, before, &points, stop) else {
                    continue;
                };
                let change = if road.kind == kind { 0 } else { road.start_cost };
                let total = cost + change + drive;
                if arrives {
                    result = Some(result.map_or(total, |r| r.min(total)));
                    continue;
                }
                let Some(at_node) = self.node_cost(target) else {
                    continue;
                };
                let id = next * 2 + usize::from(next_reverse);
                if total + at_node < best[id] {
                    best[id] = total + at_node;
                    queue.push(Reverse((total + at_node, id)));
                }
            }
        }
        result
    }
}

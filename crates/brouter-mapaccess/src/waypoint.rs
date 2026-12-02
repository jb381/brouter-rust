//! Waypoint snapping and island pair exclusion matching
//! `MatchedWaypoint`, `OsmNodePairSet`, and `WaypointMatcherImpl`.

use std::cmp::Ordering;
use std::collections::HashSet;

use brouter_codec::WaypointMatcher;
use brouter_util::{RawCoord, direction, direction_diff, lon_lat_to_meter_scales};

const MAX_CANDIDATES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum WaypointType {
    #[default]
    Shaping = 1,
    Meeting = 2,
    Direct = 3,
    Roundtrip = 4,
}

/// Set of forbidden/island `(n1, n2)` node-ID pairs skipped during waypoint matching
/// (matching `OsmNodePairSet` with temp pairs and freeze cycles).
#[derive(Debug, Default, Clone)]
pub struct NodePairSet {
    pairs: HashSet<(u64, u64)>,
    temp_pairs: HashSet<(u64, u64)>,
    freeze_count: usize,
}

impl NodePairSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_pair(&mut self, n1: u64, n2: u64) {
        self.pairs.insert((n1, n2));
        self.pairs.insert((n2, n1));
    }

    pub fn add_temp_pair(&mut self, n1: u64, n2: u64) {
        self.temp_pairs.insert((n1, n2));
        self.temp_pairs.insert((n2, n1));
    }

    pub fn clear_temp_pairs(&mut self) {
        self.temp_pairs.clear();
    }

    pub fn freeze_temp_pairs(&mut self) {
        self.pairs.extend(self.temp_pairs.drain());
        self.freeze_count += 1;
    }

    pub fn freeze_count(&self) -> usize {
        self.freeze_count
    }

    pub fn has_pair(&self, n1: u64, n2: u64) -> bool {
        self.pairs.contains(&(n1, n2))
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pairs.len() / 2
    }

    pub fn clear(&mut self) {
        self.pairs.clear();
        self.temp_pairs.clear();
        self.freeze_count = 0;
    }
}

/// One candidate snapped edge for a waypoint.
#[derive(Debug, Clone)]
pub struct WaypointCandidate {
    pub waypoint: RawCoord,
    pub crosspoint: RawCoord,
    pub node1: RawCoord,
    pub node2: RawCoord,
    pub name: String,
    pub radius: f64,
    pub direction_diff: f64,
    pub direction_to_next: f64,
}

/// A user waypoint and its snapped graph edge (`node1`, `node2`, `crosspoint`).
#[derive(Debug, Clone)]
pub struct MatchedWaypoint {
    pub name: String,
    pub waypoint: RawCoord,
    pub crosspoint: Option<RawCoord>,
    pub corrected_point: Option<RawCoord>,
    pub node1: Option<RawCoord>,
    pub node2: Option<RawCoord>,
    pub radius: f64,
    pub wpt_type: WaypointType,
    pub index_in_track: usize,
    pub direction_to_next: f64,
    pub direction_diff: f64,
    pub way_nearest: Vec<WaypointCandidate>,
    pub has_update: bool,
}

impl MatchedWaypoint {
    pub fn new(name: impl Into<String>, waypoint: RawCoord) -> Self {
        Self {
            name: name.into(),
            waypoint,
            crosspoint: None,
            corrected_point: None,
            node1: None,
            node2: None,
            radius: 0.0,
            wpt_type: WaypointType::Shaping,
            index_in_track: 0,
            direction_to_next: -1.0,
            direction_diff: 361.0,
            way_nearest: Vec::new(),
            has_update: false,
        }
    }
}

/// Matches decoded routable way geometries against a list of waypoints.
#[derive(Debug)]
pub struct WaypointMatcherImpl<'a> {
    waypoints: &'a mut [MatchedWaypoint],
    island_pairs: &'a NodePairSet,
    lon_start: i32,
    lat_start: i32,
    lon_target: i32,
    lat_target: i32,
    lon_last: i32,
    lat_last: i32,
    any_update: bool,
    use_as_start_way: bool,
    max_distance: f64,
    pub use_dynamic_range: bool,
}

impl<'a> WaypointMatcherImpl<'a> {
    pub fn new(
        waypoints: &'a mut [MatchedWaypoint],
        mut max_distance: f64,
        island_pairs: &'a NodePairSet,
    ) -> Self {
        let mut use_dynamic_range = false;
        if max_distance < 0.0 {
            max_distance = -max_distance;
            use_dynamic_range = true;
        }

        let len = waypoints.len();
        for i in 0..len {
            waypoints[i].radius = max_distance;
            if i > 0 && waypoints[i].direction_to_next == -1.0 {
                let prev = waypoints[i - 1].waypoint;
                let curr = waypoints[i].waypoint;
                waypoints[i - 1].direction_to_next =
                    direction(prev.ilon, prev.ilat, curr.ilon, curr.ilat);
            }
        }
        if len >= 2 {
            let last = waypoints[len - 1].waypoint;
            let prev = waypoints[len - 2].waypoint;
            waypoints[len - 1].direction_to_next =
                direction(last.ilon, last.ilat, prev.ilon, prev.ilat);
        } else if len == 1 {
            waypoints[0].direction_to_next = -1.0;
        }

        Self {
            waypoints,
            island_pairs,
            lon_start: 0,
            lat_start: 0,
            lon_target: 0,
            lat_target: 0,
            lon_last: 0,
            lat_last: 0,
            any_update: false,
            use_as_start_way: true,
            max_distance,
            use_dynamic_range,
        }
    }

    #[inline]
    pub fn needs_retry(&self, idx: usize, retry_range: f64) -> bool {
        self.waypoints
            .get(idx)
            .is_some_and(|w| w.crosspoint.is_none() || w.radius > retry_range)
    }

    fn check_segment(&mut self, lon1: i32, lat1: i32, lon2: i32, lat2: i32) {
        let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
        let dx = f64::from(lon2 - lon1) * dlon2m;
        let dy = f64::from(lat2 - lat1) * dlat2m;
        let d = (dy * dy + dx * dx).sqrt();
        if d == 0.0 {
            return;
        }

        let len = self.waypoints.len();
        for i in 0..len {
            if !self.use_as_start_way && i == 0 {
                continue;
            }
            let prev_is_direct = i > 0 && self.waypoints[i - 1].wpt_type == WaypointType::Direct;
            let mwp = &mut self.waypoints[i];
            if mwp.wpt_type == WaypointType::Direct && (i == 0 || prev_is_direct) {
                if mwp.crosspoint.is_none() {
                    mwp.crosspoint = Some(mwp.waypoint);
                    mwp.has_update = true;
                    self.any_update = true;
                }
                continue;
            }

            let wp = mwp.waypoint;
            let x1 = f64::from(lon1 - wp.ilon) * dlon2m;
            let y1 = f64::from(lat1 - wp.ilat) * dlat2m;
            let x2 = f64::from(lon2 - wp.ilon) * dlon2m;
            let y2 = f64::from(lat2 - wp.ilat) * dlat2m;
            let r12 = x1 * x1 + y1 * y1;
            let r22 = x2 * x2 + y2 * y2;
            let mut radius = if r12 < r22 {
                (y1 * dx - x1 * dy).abs() / d
            } else {
                (y2 * dx - x2 * dy).abs() / d
            };

            if radius <= mwp.radius {
                let mut s1 = x1 * dx + y1 * dy;
                let mut s2 = x2 * dx + y2 * dy;
                if s1 < 0.0 {
                    s1 = -s1;
                    s2 = -s2;
                }
                if s2 > 0.0 {
                    radius = (if s1 < s2 { r12 } else { r22 }).sqrt();
                    if radius > mwp.radius {
                        continue;
                    }
                }
                mwp.radius = radius;
                mwp.has_update = true;
                self.any_update = true;

                let cp = if s2 < 0.0 {
                    let way_fraction = -s2 / (d * d);
                    let xm = x2 - way_fraction * dx;
                    let ym = y2 - way_fraction * dy;
                    RawCoord::new(
                        (xm / dlon2m + f64::from(wp.ilon)) as i32,
                        (ym / dlat2m + f64::from(wp.ilat)) as i32,
                    )
                } else if s1 > s2 {
                    RawCoord::new(lon2, lat2)
                } else {
                    RawCoord::new(lon1, lat1)
                };
                mwp.crosspoint = Some(cp);
            }
        }
    }
}

fn push_candidate(ways: &mut Vec<WaypointCandidate>, cand: WaypointCandidate) {
    if let Some(existing) = ways.iter_mut().find(|w| {
        w.node1 == cand.node1 && w.node2 == cand.node2 && w.crosspoint == cand.crosspoint
    }) {
        if cand.radius < existing.radius {
            *existing = cand;
        }
    } else {
        ways.push(cand);
    }
    ways.sort_by(|a, b| {
        a.radius
            .total_cmp(&b.radius)
            .then_with(|| a.direction_diff.total_cmp(&b.direction_diff))
            .then(Ordering::Equal)
    });
    if ways.len() > MAX_CANDIDATES {
        ways.truncate(MAX_CANDIDATES);
    }
}

impl WaypointMatcher for WaypointMatcherImpl<'_> {
    fn start(
        &mut self,
        ilon_start: i32,
        ilat_start: i32,
        ilon_target: i32,
        ilat_target: i32,
        use_as_start_way: bool,
    ) -> bool {
        if !self.island_pairs.is_empty() {
            let n1 = RawCoord::new(ilon_start, ilat_start).pack_id();
            let n2 = RawCoord::new(ilon_target, ilat_target).pack_id();
            if self.island_pairs.has_pair(n1, n2) {
                return false;
            }
        }
        self.lon_last = ilon_start;
        self.lat_last = ilat_start;
        self.lon_start = ilon_start;
        self.lat_start = ilat_start;
        self.lon_target = ilon_target;
        self.lat_target = ilat_target;
        self.any_update = false;
        self.use_as_start_way = use_as_start_way;
        true
    }

    fn transfer_node(&mut self, ilon: i32, ilat: i32) {
        self.check_segment(self.lon_last, self.lat_last, ilon, ilat);
        self.lon_last = ilon;
        self.lat_last = ilat;
    }

    fn end(&mut self) {
        self.check_segment(self.lon_last, self.lat_last, self.lon_target, self.lat_target);
        if !self.any_update {
            return;
        }
        let start_c = RawCoord::new(self.lon_start, self.lat_start);
        let target_c = RawCoord::new(self.lon_target, self.lat_target);

        for mwp in self.waypoints.iter_mut() {
            if !mwp.has_update {
                continue;
            }
            mwp.has_update = false;
            let Some(cp) = mwp.crosspoint else {
                continue;
            };

            let angle_fwd = direction(start_c.ilon, start_c.ilat, target_c.ilon, target_c.ilat);
            let diff_fwd = direction_diff(mwp.direction_to_next, angle_fwd);
            push_candidate(
                &mut mwp.way_nearest,
                WaypointCandidate {
                    waypoint: mwp.waypoint,
                    crosspoint: cp,
                    node1: start_c,
                    node2: target_c,
                    name: format!("{}_w_{}", mwp.name, cp.ilon.wrapping_add(cp.ilat)),
                    radius: mwp.radius,
                    direction_diff: diff_fwd,
                    direction_to_next: mwp.direction_to_next,
                },
            );

            let angle_rev = direction(target_c.ilon, target_c.ilat, start_c.ilon, start_c.ilat);
            let diff_rev = direction_diff(mwp.direction_to_next, angle_rev);
            push_candidate(
                &mut mwp.way_nearest,
                WaypointCandidate {
                    waypoint: mwp.waypoint,
                    crosspoint: cp,
                    node1: target_c,
                    node2: start_c,
                    name: format!("{}_w2_{}", mwp.name, cp.ilon.wrapping_add(cp.ilat)),
                    radius: mwp.radius,
                    direction_diff: diff_rev,
                    direction_to_next: mwp.direction_to_next,
                },
            );

            if let Some(best) = mwp.way_nearest.first() {
                mwp.crosspoint = Some(best.crosspoint);
                mwp.node1 = Some(best.node1);
                mwp.node2 = Some(best.node2);
                mwp.direction_diff = best.direction_diff;
                mwp.radius = best.radius;
            }
        }
    }

    fn has_match(&self, lon: i32, lat: i32) -> bool {
        self.waypoints.iter().any(|mwp| {
            mwp.waypoint.ilon == lon
                && mwp.waypoint.ilat == lat
                && (mwp.radius < self.max_distance || mwp.crosspoint.is_some())
        })
    }
}

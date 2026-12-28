//! Waypoint snapping and island pair exclusion matching
//! `MatchedWaypoint`, `OsmNodePairSet`, and `WaypointMatcherImpl`.

use std::collections::HashSet;

use brouter_codec::WaypointMatcher;
use brouter_util::{
    FastBuildHasher, RawCoord, SegmentGeo, direction, direction_diff, lon_lat_to_meter_scales,
};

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
    pairs: HashSet<(u64, u64), FastBuildHasher>,
    temp_pairs: HashSet<(u64, u64), FastBuildHasher>,
    freeze_count: usize,
}

impl NodePairSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_temp_pair(&mut self, n1: u64, n2: u64) {
        self.temp_pairs.insert((n1, n2));
        self.temp_pairs.insert((n2, n1));
    }

    pub fn clear_temp_pairs(&mut self) {
        self.temp_pairs.clear();
    }

    pub fn has_temp_pairs(&self) -> bool {
        !self.temp_pairs.is_empty()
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

/// Returns whether waypoint `idx` borders at least one routed leg (or is a non-direct single query)
/// and therefore needs road-network snapping.
#[inline]
pub fn waypoint_needs_snapping(waypoints: &[MatchedWaypoint], idx: usize) -> bool {
    if waypoints.len() == 1 {
        return waypoints[0].wpt_type != WaypointType::Direct;
    }
    let has_in = idx > 0 && waypoints[idx - 1].wpt_type != WaypointType::Direct;
    let has_out = idx + 1 < waypoints.len() && waypoints[idx].wpt_type != WaypointType::Direct;
    has_in || has_out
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
            if i > 0 && waypoints[i - 1].direction_to_next == -1.0 {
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
    pub fn has_match_idx(&self, idx: usize) -> bool {
        self.waypoints
            .get(idx)
            .is_some_and(|mwp| mwp.radius < self.max_distance || mwp.crosspoint.is_some())
    }

    #[inline]
    pub fn needs_retry(&self, idx: usize, retry_range: f64) -> bool {
        self.waypoints
            .get(idx)
            .is_some_and(|w| w.crosspoint.is_none() || w.radius > retry_range)
    }

    fn check_segment(&mut self, lon1: i32, lat1: i32, lon2: i32, lat2: i32) {
        let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
        let seg = SegmentGeo::new(
            RawCoord::new(lon1, lat1),
            RawCoord::new(lon2, lat2),
            dlon2m,
            dlat2m,
        );
        if seg.d == 0.0 {
            return;
        }

        for i in 0..self.waypoints.len() {
            if !self.use_as_start_way && i == 0 {
                continue;
            }
            if !waypoint_needs_snapping(self.waypoints, i) {
                continue;
            }
            let mwp = &mut self.waypoints[i];
            if let Some(proj) = seg.project_point(mwp.waypoint, mwp.radius, true) {
                mwp.radius = proj.radius;
                mwp.has_update = true;
                self.any_update = true;
                mwp.crosspoint = Some(proj.point);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_to_next_preserves_existing_prev_direction() {
        let mut wps = vec![
            MatchedWaypoint::new("a", RawCoord::new(188_000_000, 140_000_000)),
            MatchedWaypoint::new("b", RawCoord::new(188_010_000, 140_000_000)),
            MatchedWaypoint::new("c", RawCoord::new(188_010_000, 140_010_000)),
        ];
        wps[0].direction_to_next = 123.0;
        let pairs = NodePairSet::new();
        let _matcher = WaypointMatcherImpl::new(&mut wps, 250.0, &pairs);
        // Existing direction on wp[0] must be preserved, while unset wp[1] gets computed (north = 0°)
        assert_eq!(wps[0].direction_to_next, 123.0);
        assert!(wps[1].direction_to_next.abs() < 1e-6);
        // Last waypoint points back to previous (south = 180°)
        assert!((wps[2].direction_to_next - 180.0).abs() < 1e-6);
    }
}

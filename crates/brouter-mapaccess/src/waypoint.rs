//! Waypoint snapping and island pair exclusion matching
//! `MatchedWaypoint`, `OsmNodePairSet`, and `WaypointMatcherImpl`.

use std::collections::HashSet;

use brouter_codec::WaypointMatcher;
use brouter_util::{
    FastBuildHasher, RawCoord, SegmentGeo, direction, direction_diff, lon_lat_to_meter_scales,
    midpoint,
};

const MAX_CANDIDATES: usize = 5;
/// Above this waypoint count, `check_segment` uses 1D longitude sweep-and-prune with prefix maxima.
const SWEEP_PRUNE_THRESHOLD: usize = 8;
/// Conservative lower bound on `lon_lat_to_meter_scales(_)[1]` across all latitudes
/// (actual minimum at equator is `0.11056724...`).
const KY_MIN: f64 = 0.110_567;

#[inline]
fn canonical_pair(n1: u64, n2: u64) -> (u64, u64) {
    if n1 <= n2 { (n1, n2) } else { (n2, n1) }
}

#[derive(Debug, Clone, Copy)]
struct WpBox {
    min_lon: i32,
    max_lon: i32,
    min_lat: i32,
    max_lat: i32,
}

impl WpBox {
    const FULL: Self = Self {
        min_lon: i32::MIN,
        max_lon: i32::MAX,
        min_lat: i32::MIN,
        max_lat: i32::MAX,
    };

    #[inline]
    fn intersects_segment(
        &self,
        seg_min_lon: i32,
        seg_max_lon: i32,
        seg_min_lat: i32,
        seg_max_lat: i32,
    ) -> bool {
        seg_max_lon >= self.min_lon
            && seg_min_lon <= self.max_lon
            && seg_max_lat >= self.min_lat
            && seg_min_lat <= self.max_lat
    }

    #[inline]
    fn union_with(self, other: Self) -> Self {
        Self {
            min_lon: self.min_lon.min(other.min_lon),
            max_lon: self.max_lon.max(other.max_lon),
            min_lat: self.min_lat.min(other.min_lat),
            max_lat: self.max_lat.max(other.max_lat),
        }
    }
}

#[inline]
fn margin_for(radius_m: f64, scale_m_per_udeg: f64) -> i64 {
    if radius_m <= 0.0 {
        return 0;
    }
    let q = radius_m / scale_m_per_udeg;
    if !q.is_finite() || q >= (i64::MAX as f64) {
        return i64::MAX;
    }
    // `floor(q) + 1 > q`, conservatively absorbing floating-point rounding at integer boundaries.
    q.floor() as i64 + 1
}

/// Computes a provably conservative integer AABB around `coord` for snapping radius `radius_m`,
/// accounting for the fact that `check_segment` evaluates `lon_lat_to_meter_scales` at the
/// segment midpoint `(lat1 + lat2) >> 1` (which may lie closer to a pole than `coord.ilat`).
fn make_wp_box(coord: RawCoord, radius_m: f64) -> WpBox {
    if !radius_m.is_finite() || !(0..=180_000_000).contains(&coord.ilat) {
        return WpBox::FULL;
    }
    if radius_m <= 0.0 {
        return WpBox {
            min_lon: coord.ilon,
            max_lon: coord.ilon,
            min_lat: coord.ilat,
            max_lat: coord.ilat,
        };
    }

    let lat_margin = margin_for(radius_m, KY_MIN);
    let w = i64::from(coord.ilat);
    let d = lat_margin.min(180_000_000);
    // Any segment in [0, 180_000_000] intersecting [w - d, w + d] has midpoint in [m_lo, m_hi].
    let m_lo = ((w - d).max(0) / 2) as i32;
    let m_hi = (((w + d).min(180_000_000) + 180_000_000) / 2) as i32;
    let kx_eff = lon_lat_to_meter_scales(m_lo)[0].min(lon_lat_to_meter_scales(m_hi)[0]);
    let lon_margin = margin_for(radius_m, kx_eff);

    let clamp_i32 = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    WpBox {
        min_lon: clamp_i32(i64::from(coord.ilon).saturating_sub(lon_margin)),
        max_lon: clamp_i32(i64::from(coord.ilon).saturating_add(lon_margin)),
        min_lat: clamp_i32(i64::from(coord.ilat).saturating_sub(lat_margin)),
        max_lat: clamp_i32(i64::from(coord.ilat).saturating_add(lat_margin)),
    }
}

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
#[derive(Debug, Clone)]
pub struct NodePairSet {
    pairs: HashSet<(u64, u64), FastBuildHasher>,
    temp_pairs: HashSet<(u64, u64), FastBuildHasher>,
    freeze_count: usize,
}

impl Default for NodePairSet {
    fn default() -> Self {
        Self {
            pairs: HashSet::with_hasher(FastBuildHasher),
            temp_pairs: HashSet::with_hasher(FastBuildHasher),
            freeze_count: 0,
        }
    }
}

impl NodePairSet {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn add_temp_pair(&mut self, n1: u64, n2: u64) {
        self.temp_pairs.insert(canonical_pair(n1, n2));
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

    #[inline]
    pub fn has_pair(&self, n1: u64, n2: u64) -> bool {
        self.pairs.contains(&canonical_pair(n1, n2))
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pairs.len()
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
    needs_snap: Vec<bool>,
    boxes: Vec<WpBox>,
    order_by_min_lon: Vec<usize>,
    prefix_max_lon: Vec<i32>,
    union_box: WpBox,
    has_active_snap: bool,
    union_dirty: bool,
    lon_start: i32,
    lat_start: i32,
    lon_target: i32,
    lat_target: i32,
    lon_last: i32,
    lat_last: i32,
    any_update: bool,
    use_as_start_way: bool,
    max_distance: f64,
    state_version: u64,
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
        max_distance: f64,
        island_pairs: &'a NodePairSet,
    ) -> Self {
        let max_distance = max_distance.abs();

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

        let needs_snap: Vec<bool> = (0..len)
            .map(|i| waypoint_needs_snapping(waypoints, i))
            .collect();
        let boxes: Vec<WpBox> = waypoints
            .iter()
            .map(|mwp| make_wp_box(mwp.waypoint, mwp.radius))
            .collect();
        let has_active_snap = needs_snap.iter().any(|&v| v);

        let mut matcher = Self {
            waypoints,
            island_pairs,
            needs_snap,
            boxes,
            order_by_min_lon: if len > SWEEP_PRUNE_THRESHOLD {
                Vec::with_capacity(len)
            } else {
                Vec::new()
            },
            prefix_max_lon: if len > SWEEP_PRUNE_THRESHOLD {
                Vec::with_capacity(len)
            } else {
                Vec::new()
            },
            union_box: WpBox::FULL,
            has_active_snap,
            union_dirty: false,
            lon_start: 0,
            lat_start: 0,
            lon_target: 0,
            lat_target: 0,
            lon_last: 0,
            lat_last: 0,
            any_update: false,
            use_as_start_way: true,
            max_distance,
            state_version: 0,
        };
        matcher.recompute_union();
        matcher
    }

    #[inline]
    fn recompute_union(&mut self) {
        let mut first = true;
        let mut u = WpBox::FULL;
        for (i, &b) in self.boxes.iter().enumerate() {
            if self.needs_snap[i] {
                if first {
                    u = b;
                    first = false;
                } else {
                    u = u.union_with(b);
                }
            }
        }
        self.union_box = u;
        if self.waypoints.len() > SWEEP_PRUNE_THRESHOLD {
            if self.order_by_min_lon.is_empty() {
                self.order_by_min_lon
                    .extend((0..self.needs_snap.len()).filter(|&i| self.needs_snap[i]));
            }
            // Stable adaptive sort is O(n) on the nearly-sorted list after a radius shrink.
            self.order_by_min_lon
                .sort_by_key(|&i| self.boxes[i].min_lon);
            self.prefix_max_lon.clear();
            let mut running_max = i32::MIN;
            for &i in &self.order_by_min_lon {
                running_max = running_max.max(self.boxes[i].max_lon);
                self.prefix_max_lon.push(running_max);
            }
        }
        self.union_dirty = false;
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
        if !self.has_active_snap || (lon1 == lon2 && lat1 == lat2) {
            return;
        }
        if self.union_dirty {
            self.recompute_union();
        }
        let seg_min_lon = lon1.min(lon2);
        let seg_max_lon = lon1.max(lon2);
        let seg_min_lat = lat1.min(lat2);
        let seg_max_lat = lat1.max(lat2);
        let use_boxes = seg_min_lat >= 0 && seg_max_lat <= 180_000_000;
        if use_boxes
            && !self.union_box.intersects_segment(
                seg_min_lon,
                seg_max_lon,
                seg_min_lat,
                seg_max_lat,
            )
        {
            return;
        }

        let mut seg: Option<SegmentGeo> = None;
        let use_sweep_prune = use_boxes && self.waypoints.len() > SWEEP_PRUNE_THRESHOLD;
        if use_sweep_prune {
            let hi = self
                .order_by_min_lon
                .partition_point(|&i| self.boxes[i].min_lon <= seg_max_lon);
            for k in (0..hi).rev() {
                if self.prefix_max_lon[k] < seg_min_lon {
                    break;
                }
                let i = self.order_by_min_lon[k];
                if !self.use_as_start_way && i == 0 {
                    continue;
                }
                if !self.boxes[i].intersects_segment(
                    seg_min_lon,
                    seg_max_lon,
                    seg_min_lat,
                    seg_max_lat,
                ) {
                    continue;
                }
                if !check_waypoint_against_segment(
                    &mut self.waypoints[i],
                    &mut self.boxes[i],
                    &mut self.any_update,
                    &mut self.union_dirty,
                    &mut seg,
                    lon1,
                    lat1,
                    lon2,
                    lat2,
                ) {
                    return;
                }
            }
        } else {
            for i in 0..self.waypoints.len() {
                if !self.needs_snap[i] || (!self.use_as_start_way && i == 0) {
                    continue;
                }
                if use_boxes
                    && !self.boxes[i].intersects_segment(
                        seg_min_lon,
                        seg_max_lon,
                        seg_min_lat,
                        seg_max_lat,
                    )
                {
                    continue;
                }
                if !check_waypoint_against_segment(
                    &mut self.waypoints[i],
                    &mut self.boxes[i],
                    &mut self.any_update,
                    &mut self.union_dirty,
                    &mut seg,
                    lon1,
                    lat1,
                    lon2,
                    lat2,
                ) {
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn check_waypoint_against_segment(
    mwp: &mut MatchedWaypoint,
    wp_box: &mut WpBox,
    any_update: &mut bool,
    union_dirty: &mut bool,
    seg: &mut Option<SegmentGeo>,
    lon1: i32,
    lat1: i32,
    lon2: i32,
    lat2: i32,
) -> bool {
    let s = *seg.get_or_insert_with(|| {
        let [dlon2m, dlat2m] = lon_lat_to_meter_scales(midpoint(lat1, lat2));
        SegmentGeo::new(
            RawCoord::new(lon1, lat1),
            RawCoord::new(lon2, lat2),
            dlon2m,
            dlat2m,
        )
    });
    if s.d2 == 0.0 {
        return false;
    }
    let prev_radius = mwp.radius;
    if let Some(proj) = s.project_point(mwp.waypoint, prev_radius, true) {
        mwp.radius = proj.radius;
        mwp.has_update = true;
        *any_update = true;
        mwp.crosspoint = Some(proj.point);
        if proj.radius < prev_radius {
            *wp_box = make_wp_box(mwp.waypoint, proj.radius);
            *union_dirty = true;
        }
    }
    true
}

#[inline]
fn compare_candidates(a: &WaypointCandidate, b: &WaypointCandidate) -> std::cmp::Ordering {
    a.radius
        .total_cmp(&b.radius)
        .then_with(|| a.direction_diff.total_cmp(&b.direction_diff))
}

fn can_skip_candidate(ways: &[WaypointCandidate], radius: f64, direction_diff: f64) -> bool {
    if ways.len() != MAX_CANDIDATES {
        return false;
    }
    let worst = &ways[MAX_CANDIDATES - 1];
    radius.total_cmp(&worst.radius).then_with(|| direction_diff.total_cmp(&worst.direction_diff))
        != std::cmp::Ordering::Less
        // Callers can seed the public candidate list before matching.
        && ways.is_sorted_by(|a, b| compare_candidates(a, b).is_le())
}

#[allow(clippy::too_many_arguments)]
fn push_candidate_lazy(
    ways: &mut Vec<WaypointCandidate>,
    waypoint: RawCoord,
    crosspoint: RawCoord,
    node1: RawCoord,
    node2: RawCoord,
    radius: f64,
    direction_diff: f64,
    direction_to_next: f64,
    make_name: impl FnOnce() -> String,
) {
    if can_skip_candidate(ways, radius, direction_diff) {
        return;
    }
    if let Some(existing) = ways
        .iter_mut()
        .find(|w| w.node1 == node1 && w.node2 == node2 && w.crosspoint == crosspoint)
    {
        if radius < existing.radius {
            *existing = WaypointCandidate {
                waypoint,
                crosspoint,
                node1,
                node2,
                name: make_name(),
                radius,
                direction_diff,
                direction_to_next,
            };
        }
    } else {
        ways.push(WaypointCandidate {
            waypoint,
            crosspoint,
            node1,
            node2,
            name: make_name(),
            radius,
            direction_diff,
            direction_to_next,
        });
    }
    ways.sort_by(compare_candidates);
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
        self.check_segment(
            self.lon_last,
            self.lat_last,
            self.lon_target,
            self.lat_target,
        );
        if !self.any_update {
            return;
        }
        self.state_version = self.state_version.wrapping_add(1);
        let start_c = RawCoord::new(self.lon_start, self.lat_start);
        let target_c = RawCoord::new(self.lon_target, self.lat_target);

        for i in 0..self.waypoints.len() {
            let mwp = &mut self.waypoints[i];
            if !mwp.has_update {
                continue;
            }
            mwp.has_update = false;
            let Some(cp) = mwp.crosspoint else {
                continue;
            };
            let prev_radius = mwp.radius;
            let wp_coord = mwp.waypoint;
            let dir_to_next = mwp.direction_to_next;
            let cp_sum = cp.ilon.wrapping_add(cp.ilat);
            let wp_name = &mwp.name;

            let angle_fwd = direction(start_c.ilon, start_c.ilat, target_c.ilon, target_c.ilat);
            let diff_fwd = direction_diff(dir_to_next, angle_fwd);
            push_candidate_lazy(
                &mut mwp.way_nearest,
                wp_coord,
                cp,
                start_c,
                target_c,
                prev_radius,
                diff_fwd,
                dir_to_next,
                || format!("{wp_name}_w_{cp_sum}"),
            );

            let angle_rev = direction(target_c.ilon, target_c.ilat, start_c.ilon, start_c.ilat);
            let diff_rev = direction_diff(dir_to_next, angle_rev);
            push_candidate_lazy(
                &mut mwp.way_nearest,
                wp_coord,
                cp,
                target_c,
                start_c,
                prev_radius,
                diff_rev,
                dir_to_next,
                || format!("{wp_name}_w2_{cp_sum}"),
            );

            if let Some(best) = mwp.way_nearest.first() {
                mwp.crosspoint = Some(best.crosspoint);
                mwp.node1 = Some(best.node1);
                mwp.node2 = Some(best.node2);
                mwp.direction_diff = best.direction_diff;
                mwp.radius = best.radius;
                if best.radius != prev_radius {
                    self.boxes[i] = make_wp_box(wp_coord, best.radius);
                    self.union_dirty = true;
                }
            }
        }
    }

    fn state_version(&self) -> u64 {
        self.state_version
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

    #[test]
    fn node_pair_set_canonical_symmetry_and_len() {
        let mut s = NodePairSet::new();
        s.add_temp_pair(42, 7);
        s.add_temp_pair(7, 42);
        s.add_temp_pair(99, 99);
        assert!(s.has_temp_pairs());
        assert!(s.is_empty());
        s.freeze_temp_pairs();
        assert_eq!(s.freeze_count(), 1);
        assert_eq!(s.len(), 2);
        assert!(s.has_pair(42, 7));
        assert!(s.has_pair(7, 42));
        assert!(s.has_pair(99, 99));
        assert!(!s.has_pair(42, 99));
    }

    #[test]
    fn aabb_and_squared_reject_match_brute_force_reference() {
        // Test mid-latitude, near-pole (89.5°N), and equator waypoints + dynamic shrinking
        let base_wps = vec![
            MatchedWaypoint::new("mid", RawCoord::new(188_700_000, 140_000_000)),
            MatchedWaypoint::new("pole", RawCoord::new(180_500_000, 179_500_000)),
            MatchedWaypoint::new("eq", RawCoord::new(180_000_000, 90_000_000)),
        ];

        // Deterministic pseudo-random segments covering near, far, and long pole-spanning edges
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_u32 = || -> u32 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 32) as u32
        };

        let mut segs: Vec<(i32, i32, i32, i32, bool)> = Vec::new();
        for (idx, wp) in base_wps.iter().enumerate() {
            for k in 0..200 {
                let spread = if k % 4 == 0 { 500 } else { 20_000 };
                let dlon1 = (next_u32() as i32) % spread;
                let dlat1 = (next_u32() as i32) % spread;
                let dlon2 = (next_u32() as i32) % spread;
                let dlat2 = (next_u32() as i32) % spread;
                let lon1 = (wp.waypoint.ilon + dlon1).clamp(0, 359_999_999);
                let lat1 = (wp.waypoint.ilat + dlat1).clamp(0, 179_999_999);
                let lon2 = (wp.waypoint.ilon + dlon2).clamp(0, 359_999_999);
                let lat2 = (wp.waypoint.ilat + dlat2).clamp(0, 179_999_999);
                segs.push((lon1, lat1, lon2, lat2, idx != 0 || k % 3 != 0));
            }
        }
        // Explicitly test long segment from equator toward pole (smaller midpoint kx than equator)
        segs.push((180_002_000, 90_000_000, 180_002_000, 179_000_000, true));

        // Run optimized WaypointMatcherImpl
        let pairs = NodePairSet::new();
        let mut opt_wps = base_wps.clone();
        {
            let mut matcher = WaypointMatcherImpl::new(&mut opt_wps, 500.0, &pairs);
            for &(lon1, lat1, lon2, lat2, use_start) in &segs {
                if matcher.start(lon1, lat1, lon2, lat2, use_start) {
                    matcher.end();
                }
            }
        }

        // Run naive brute-force reference with zero AABB pruning
        let mut ref_wps = base_wps;
        for wp in &mut ref_wps {
            wp.radius = 500.0;
        }
        for &(lon1, lat1, lon2, lat2, use_start) in &segs {
            let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
            let seg = SegmentGeo::new(
                RawCoord::new(lon1, lat1),
                RawCoord::new(lon2, lat2),
                dlon2m,
                dlat2m,
            );
            if seg.d2 == 0.0 {
                continue;
            }
            for (i, mwp) in ref_wps.iter_mut().enumerate() {
                if !use_start && i == 0 {
                    continue;
                }
                if let Some(proj) = seg.project_point(mwp.waypoint, mwp.radius, true) {
                    mwp.radius = proj.radius;
                    mwp.crosspoint = Some(proj.point);
                }
            }
        }

        for (opt, rf) in opt_wps.iter().zip(ref_wps.iter()) {
            assert_eq!(
                opt.radius.to_bits(),
                rf.radius.to_bits(),
                "radius mismatch for {}",
                opt.name
            );
            assert_eq!(
                opt.crosspoint, rf.crosspoint,
                "crosspoint mismatch for {}",
                opt.name
            );
        }
    }

    #[test]
    fn sweep_and_prune_50_waypoints_matches_brute_force_reference() {
        let mut base_wps: Vec<MatchedWaypoint> = (0..50i32)
            .map(|i| {
                // Shuffle longitude order deliberately to exercise sorting in recompute_union.
                let slot = (i * 17) % 50;
                MatchedWaypoint::new(
                    format!("swp{i}"),
                    RawCoord::new(188_680_000 + slot * 2_000, 139_980_000 + (i % 7) * 8_000),
                )
            })
            .collect();
        // Mix in Direct leg endpoints so some waypoints have needs_snap == false.
        base_wps[10].wpt_type = WaypointType::Direct;
        base_wps[11].wpt_type = WaypointType::Direct;
        base_wps[25].wpt_type = WaypointType::Direct;

        let mut state = 0xfeed_face_cafe_beef_u64;
        let mut next_u32 = || -> u32 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 32) as u32
        };

        let mut segs: Vec<(i32, i32, i32, i32, bool)> = Vec::new();
        for (idx, wp) in base_wps.iter().enumerate() {
            for k in 0..20 {
                let spread = if k % 3 == 0 { 600 } else { 12_000 };
                let dlon1 = (next_u32() as i32) % spread;
                let dlat1 = (next_u32() as i32) % spread;
                let dlon2 = (next_u32() as i32) % spread;
                let dlat2 = (next_u32() as i32) % spread;
                let lon1 = (wp.waypoint.ilon + dlon1).clamp(0, 359_999_999);
                let lat1 = (wp.waypoint.ilat + dlat1).clamp(0, 179_999_999);
                let lon2 = (wp.waypoint.ilon + dlon2).clamp(0, 359_999_999);
                let lat2 = (wp.waypoint.ilat + dlat2).clamp(0, 179_999_999);
                segs.push((lon1, lat1, lon2, lat2, idx != 0 || k % 4 != 0));
            }
        }
        // Segment outside [0, 180_000_000] latitude exercises the non-box fallback branch.
        segs.push((188_700_000, -5_000, 188_701_000, 140_000_000, true));

        let needs_snap: Vec<bool> = (0..base_wps.len())
            .map(|i| waypoint_needs_snapping(&base_wps, i))
            .collect();
        let pairs = NodePairSet::new();
        let mut opt_wps = base_wps.clone();
        {
            let mut matcher = WaypointMatcherImpl::new(&mut opt_wps, 350.0, &pairs);
            for &(lon1, lat1, lon2, lat2, use_start) in &segs {
                if matcher.start(lon1, lat1, lon2, lat2, use_start) {
                    matcher.end();
                }
            }
        }

        let mut ref_wps = base_wps;
        for wp in &mut ref_wps {
            wp.radius = 350.0;
        }
        for &(lon1, lat1, lon2, lat2, use_start) in &segs {
            let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
            let seg = SegmentGeo::new(
                RawCoord::new(lon1, lat1),
                RawCoord::new(lon2, lat2),
                dlon2m,
                dlat2m,
            );
            if seg.d2 == 0.0 {
                continue;
            }
            for (i, mwp) in ref_wps.iter_mut().enumerate() {
                if !needs_snap[i] || (!use_start && i == 0) {
                    continue;
                }
                if let Some(proj) = seg.project_point(mwp.waypoint, mwp.radius, true) {
                    mwp.radius = proj.radius;
                    mwp.crosspoint = Some(proj.point);
                }
            }
        }

        for (opt, rf) in opt_wps.iter().zip(ref_wps.iter()) {
            assert_eq!(
                opt.radius.to_bits(),
                rf.radius.to_bits(),
                "radius mismatch for {}",
                opt.name
            );
            assert_eq!(
                opt.crosspoint, rf.crosspoint,
                "crosspoint mismatch for {}",
                opt.name
            );
        }
    }
}

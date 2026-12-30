//! Optional per-leg routing cache interface.
//!
//! The engine never owns or implements a cache. A host that wants one passes a
//! [`RoutingCache`] implementation, keyed by the exact leg search inputs built here.

use std::sync::Arc;

use brouter_mapaccess::{MatchedWaypoint, WaypointType};
use brouter_util::RawCoord;

use crate::config::{RoutingConfig, RoutingRequest};
use brouter_util::direction;
use crate::nogo::{NogoArea, NogoPolygon};
use crate::track::OsmTrack;

/// Optional host-provided cache for finished legs.
///
/// Implementations must compare keys in full (not just by hash), may ignore inserts,
/// and must be safe to share between worker threads.
pub trait RoutingCache: Send + Sync {
    fn get_leg(&self, key: &LegCacheKey) -> Option<Arc<OsmTrack>>;
    fn insert_leg(&self, key: LegCacheKey, track: Arc<OsmTrack>);

    fn get_matched_waypoint(&self, _key: &WaypointMatchKey) -> Option<Arc<MatchedWaypoint>> {
        None
    }
    fn insert_matched_waypoint(&self, _key: WaypointMatchKey, _waypoint: Arc<MatchedWaypoint>) {}
}

#[inline]
fn coord(c: RawCoord) -> (i32, i32) {
    (c.ilon, c.ilat)
}

#[inline]
fn opt_coord(c: Option<RawCoord>) -> Option<(i32, i32)> {
    c.map(coord)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegConfigKey {
    car_mode: bool,
    bike_mode: bool,
    foot_mode: bool,
    consider_turn_restrictions: bool,
    pass1_coefficient_bits: u64,
    pass2_coefficient_bits: u64,
    elevation_penalty_buffer: i32,
    elevation_max_buffer: i32,
    elevation_buffer_reduce: i32,
    waypoint_catching_range_bits: u64,
    use_dynamic_distance: bool,
    show_speed_profile: bool,
    inverse_routing: bool,
    show_time: bool,
    turn_instruction_mode: u8,
    turn_instruction_catching_range_bits: u64,
    turn_instruction_roundabouts: bool,
    total_mass_bits: u64,
    max_speed_bits: u64,
    s_c_x_bits: u64,
    default_c_r_bits: u64,
    biker_power_bits: u64,
    consider_crossing: bool,
    crossing_prio_h: i32,
    crossing_prio_l: i32,
    cost_to_left_from_h: [i32; 6],
    cost_to_right_from_h: [i32; 6],
}

impl LegConfigKey {
    fn from_config(cfg: &RoutingConfig) -> Self {
        let RoutingConfig {
            car_mode,
            bike_mode,
            foot_mode,
            consider_turn_restrictions,
            pass1_coefficient,
            pass2_coefficient,
            elevation_penalty_buffer,
            elevation_max_buffer,
            elevation_buffer_reduce,
            waypoint_catching_range,
            use_dynamic_distance,
            show_speed_profile,
            inverse_routing,
            show_time,
            turn_instruction_mode,
            turn_instruction_catching_range,
            turn_instruction_roundabouts,
            total_mass,
            max_speed,
            s_c_x,
            default_c_r,
            biker_power,
            consider_crossing,
            crossing_prio_h,
            crossing_prio_l,
            cost_to_left_from_h,
            cost_to_right_from_h,
            timeout_ms,
        } = cfg;
        // `timeout_ms` is a per-request deadline, not a search input: caching it would
        // make every request miss because the remaining budget differs.
        let _deadline = timeout_ms;
        Self {
            car_mode: *car_mode,
            bike_mode: *bike_mode,
            foot_mode: *foot_mode,
            consider_turn_restrictions: *consider_turn_restrictions,
            pass1_coefficient_bits: pass1_coefficient.to_bits(),
            pass2_coefficient_bits: pass2_coefficient.to_bits(),
            elevation_penalty_buffer: *elevation_penalty_buffer,
            elevation_max_buffer: *elevation_max_buffer,
            elevation_buffer_reduce: *elevation_buffer_reduce,
            waypoint_catching_range_bits: waypoint_catching_range.to_bits(),
            use_dynamic_distance: *use_dynamic_distance,
            show_speed_profile: *show_speed_profile,
            inverse_routing: *inverse_routing,
            show_time: *show_time,
            turn_instruction_mode: turn_instruction_mode.code(),
            turn_instruction_catching_range_bits: turn_instruction_catching_range.to_bits(),
            turn_instruction_roundabouts: *turn_instruction_roundabouts,
            total_mass_bits: total_mass.to_bits(),
            max_speed_bits: max_speed.to_bits(),
            s_c_x_bits: s_c_x.to_bits(),
            default_c_r_bits: default_c_r.to_bits(),
            biker_power_bits: biker_power.to_bits(),
            consider_crossing: *consider_crossing,
            crossing_prio_h: *crossing_prio_h,
            crossing_prio_l: *crossing_prio_l,
            cost_to_left_from_h: *cost_to_left_from_h,
            cost_to_right_from_h: *cost_to_right_from_h,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegPolygonKey {
    points: Vec<(i32, i32)>,
    closed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegNogoKey {
    name: String,
    center: (i32, i32),
    radius_bits: u64,
    weight_bits: Option<u64>,
    polygon: Option<LegPolygonKey>,
}

impl LegNogoKey {
    fn from_nogo(nogo: &NogoArea) -> Self {
        let NogoArea {
            name,
            center,
            radius,
            weight,
            polygon,
        } = nogo;
        Self {
            name: name.clone(),
            center: coord(*center),
            radius_bits: radius.to_bits(),
            weight_bits: weight.map(f64::to_bits),
            polygon: polygon.as_ref().map(|poly| {
                let NogoPolygon { points, closed } = poly;
                LegPolygonKey {
                    points: points.iter().map(|&p| coord(p)).collect(),
                    closed: *closed,
                }
            }),
        }
    }
}

/// Matched endpoint state read by the leg search: the snapped coordinate, matched edge
/// nodes and waypoint type. The name only appears in the errors of failed searches, which are
/// never cached, and hosts number via points, so it would turn an inserted point into a miss
/// for every later leg. Selection-only fields (`radius`, candidate list, direction metrics, `corrected_point`, `has_update`) and
/// the output position `index_in_track` are not read when searching a leg.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegWaypointKey {
    waypoint: (i32, i32),
    crosspoint: Option<(i32, i32)>,
    node1: Option<(i32, i32)>,
    node2: Option<(i32, i32)>,
    wpt_type: u8,
}

impl LegWaypointKey {
    fn from_matched(mwp: &MatchedWaypoint) -> Self {
        let MatchedWaypoint {
            name,
            waypoint,
            crosspoint,
            corrected_point,
            node1,
            node2,
            radius,
            wpt_type,
            index_in_track,
            direction_to_next,
            direction_diff,
            way_nearest,
            has_update,
        } = mwp;
        let _not_read_by_leg_search = (
            name,
            corrected_point,
            radius,
            index_in_track,
            direction_to_next,
            direction_diff,
            way_nearest,
            has_update,
        );
        Self {
            waypoint: coord(*waypoint),
            crosspoint: opt_coord(*crosspoint),
            node1: opt_coord(*node1),
            node2: opt_coord(*node2),
            wpt_type: *wpt_type as u8,
        }
    }
}

/// Everything that determines the snap result of one waypoint independently of all other
/// waypoints (neighbour coordinates enter only through `direction_to_next`). The name does not
/// influence the match; the engine puts the current one on a cached result.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WaypointMatchKey {
    coord: (i32, i32),
    wpt_type: u8,
    needs_snap: bool,
    is_first: bool,
    is_last: bool,
    prev_is_direct: bool,
    next_is_direct: bool,
    direction_to_next_bits: u64,
    max_distance_bits: u64,
    use_dynamic_distance: bool,
}

impl WaypointMatchKey {
    pub fn from_request(
        req: &RoutingRequest,
        idx: usize,
        max_distance: f64,
        use_dynamic_distance: bool,
    ) -> Self {
        let waypoints = &req.waypoints;
        let len = waypoints.len();
        let type_of = |i: usize| {
            if waypoints[i].is_direct {
                WaypointType::Direct
            } else if waypoints[i].is_meeting {
                WaypointType::Meeting
            } else {
                WaypointType::Shaping
            }
        };
        let own_type = type_of(idx);
        let needs_snap = if len == 1 {
            own_type != WaypointType::Direct
        } else {
            let has_in = idx > 0 && type_of(idx - 1) != WaypointType::Direct;
            let has_out = idx + 1 < len && own_type != WaypointType::Direct;
            has_in || has_out
        };
        let direction_to_next = if len < 2 {
            -1.0
        } else if idx == len - 1 {
            let a = waypoints[len - 1].coord;
            let b = waypoints[len - 2].coord;
            direction(a.ilon, a.ilat, b.ilon, b.ilat)
        } else {
            let a = waypoints[idx].coord;
            let b = waypoints[idx + 1].coord;
            direction(a.ilon, a.ilat, b.ilon, b.ilat)
        };
        Self {
            coord: coord(waypoints[idx].coord),
            wpt_type: own_type as u8,
            needs_snap,
            is_first: idx == 0,
            is_last: idx + 1 == len,
            prev_is_direct: idx > 0 && type_of(idx - 1) == WaypointType::Direct,
            next_is_direct: idx + 1 < len && type_of(idx + 1) == WaypointType::Direct,
            direction_to_next_bits: direction_to_next.to_bits(),
            max_distance_bits: max_distance.to_bits(),
            use_dynamic_distance,
        }
    }

    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + 32
    }
}

/// Every input that can change one finished leg.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LegCacheKey {
    config: LegConfigKey,
    nogos: Vec<LegNogoKey>,
    start: LegWaypointKey,
    end: LegWaypointKey,
    /// Effective start heading, present only for leg 0 when the request supplied one.
    heading: Option<i32>,
    inverse_routing: bool,
    /// Sorted node IDs of earlier alternatives' reference set for this leg (empty at alt 0).
    ref_nodes: Vec<u64>,
}

impl LegCacheKey {
    pub fn from_request(
        cfg: &RoutingConfig,
        nogos: &[NogoArea],
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        heading_valid: bool,
        heading: Option<i32>,
        ref_nodes: Option<&[u64]>,
    ) -> Self {
        let mut ref_nodes = ref_nodes.map_or_else(Vec::new, <[u64]>::to_vec);
        ref_nodes.sort_unstable();
        Self {
            config: LegConfigKey::from_config(cfg),
            nogos: nogos.iter().map(LegNogoKey::from_nogo).collect(),
            start: LegWaypointKey::from_matched(start_wp),
            end: LegWaypointKey::from_matched(end_wp),
            heading: heading_valid.then_some(heading).flatten(),
            inverse_routing: cfg.inverse_routing,
            ref_nodes,
        }
    }

    /// Heap bytes retained by this key, used by host caches for byte-budget accounting.
    pub fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.nogos.capacity() * std::mem::size_of::<LegNogoKey>()
            + self
                .nogos
                .iter()
                .map(|n| {
                    n.name.capacity()
                        + n.polygon.as_ref().map_or(0, |p| {
                            p.points.capacity() * std::mem::size_of::<(i32, i32)>()
                        })
                })
                .sum::<usize>()
            + self.ref_nodes.capacity() * std::mem::size_of::<u64>()
            + 64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_mapaccess::WaypointCandidate;
    use brouter_util::RawCoord;

    use crate::config::{RoutingConfig, TurnInstructionMode};

    fn cfg() -> RoutingConfig {
        RoutingConfig {
            car_mode: false,
            bike_mode: true,
            foot_mode: false,
            consider_turn_restrictions: true,
            pass1_coefficient: 1.5,
            pass2_coefficient: 0.0,
            elevation_penalty_buffer: 5_000_000,
            elevation_max_buffer: 10_000_000,
            elevation_buffer_reduce: 0,
            waypoint_catching_range: 250.0,
            use_dynamic_distance: true,
            show_speed_profile: false,
            inverse_routing: false,
            show_time: false,
            turn_instruction_mode: TurnInstructionMode::None,
            turn_instruction_catching_range: 40.0,
            turn_instruction_roundabouts: true,
            total_mass: 90.0,
            max_speed: 12.5,
            s_c_x: 0.225,
            default_c_r: 0.01,
            biker_power: 100.0,
            consider_crossing: false,
            crossing_prio_h: 0,
            crossing_prio_l: 0,
            cost_to_left_from_h: [0; 6],
            cost_to_right_from_h: [0; 6],
            timeout_ms: Some(60_000),
        }
    }

    fn matched(name: &str, lon: i32, lat: i32) -> MatchedWaypoint {
        let wp = RawCoord::new(lon, lat);
        let n1 = RawCoord::new(lon + 10, lat);
        let n2 = RawCoord::new(lon - 10, lat);
        let cp = RawCoord::new(lon, lat);
        MatchedWaypoint {
            name: name.to_owned(),
            waypoint: wp,
            crosspoint: Some(cp),
            corrected_point: Some(cp),
            node1: Some(n1),
            node2: Some(n2),
            radius: 3.5,
            wpt_type: WaypointType::Shaping,
            index_in_track: 0,
            direction_to_next: 45.0,
            direction_diff: 0.0,
            way_nearest: vec![WaypointCandidate {
                waypoint: wp,
                crosspoint: cp,
                node1: n1,
                node2: n2,
                name: format!("{name}_w"),
                radius: 3.5,
                direction_diff: 0.0,
                direction_to_next: 45.0,
            }],
            has_update: false,
        }
    }

    fn key(cfg: &RoutingConfig, nogos: &[NogoArea]) -> LegCacheKey {
        let start = matched("start", 188_681_000, 140_111_000);
        let end = matched("end", 188_691_000, 140_121_000);
        LegCacheKey::from_request(cfg, nogos, &start, &end, false, None, None)
    }

    #[test]
    fn leg_key_covers_every_search_field() {
        let base_cfg = cfg();
        let base = key(&base_cfg, &[]);
        // Timeout is a deadline, not a search input.
        let mut timed = cfg();
        timed.timeout_ms = Some(1);
        assert_eq!(base, key(&timed, &[]));

        type ConfigMutation = Box<dyn Fn(&mut RoutingConfig)>;
        let mutations: Vec<ConfigMutation> = vec![
            Box::new(|c| c.car_mode = true),
            Box::new(|c| c.bike_mode = false),
            Box::new(|c| c.foot_mode = true),
            Box::new(|c| c.consider_turn_restrictions = false),
            Box::new(|c| c.pass1_coefficient = 1.6),
            Box::new(|c| c.pass2_coefficient = 0.1),
            Box::new(|c| c.elevation_penalty_buffer += 1),
            Box::new(|c| c.elevation_max_buffer += 1),
            Box::new(|c| c.elevation_buffer_reduce += 1),
            Box::new(|c| c.waypoint_catching_range = 500.0),
            Box::new(|c| c.use_dynamic_distance = false),
            Box::new(|c| c.show_speed_profile = true),
            Box::new(|c| c.inverse_routing = true),
            Box::new(|c| c.show_time = true),
            Box::new(|c| c.turn_instruction_mode = TurnInstructionMode::OsmAndStyle),
            Box::new(|c| c.turn_instruction_catching_range = 50.0),
            Box::new(|c| c.turn_instruction_roundabouts = false),
            Box::new(|c| c.total_mass = 80.0),
            Box::new(|c| c.max_speed = 10.0),
            Box::new(|c| c.s_c_x = 0.1),
            Box::new(|c| c.default_c_r = 0.02),
            Box::new(|c| c.biker_power = 120.0),
            Box::new(|c| c.consider_crossing = true),
            Box::new(|c| c.crossing_prio_h = 1),
            Box::new(|c| c.crossing_prio_l = 1),
            Box::new(|c| c.cost_to_left_from_h[2] = 7),
            Box::new(|c| c.cost_to_right_from_h[5] = 9),
        ];
        for (idx, mutate) in mutations.iter().enumerate() {
            let mut c = cfg();
            mutate(&mut c);
            assert_ne!(base, key(&c, &[]), "config mutation {idx}");
        }

        let start = matched("start", 188_681_000, 140_111_000);
        let end = matched("end", 188_691_000, 140_121_000);
        let mk = |start: &MatchedWaypoint,
                  end: &MatchedWaypoint,
                  heading_valid: bool,
                  heading: Option<i32>,
                  refs: Option<&[u64]>| {
            LegCacheKey::from_request(
                &base_cfg,
                &[],
                start,
                end,
                heading_valid,
                heading,
                refs,
            )
        };
        let base_m = mk(&start, &end, false, None, None);

        let mut m = start.clone();
        m.crosspoint = Some(RawCoord::new(1, 2));
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.node1 = Some(RawCoord::new(1, 2));
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.node2 = None;
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.wpt_type = WaypointType::Direct;
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.wpt_type = WaypointType::Meeting;
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.waypoint = RawCoord::new(1, 2);
        assert_ne!(base_m, mk(&m, &end, false, None, None));
        // Selection-only / output fields are not read by the leg search and stay out of the key.
        let mut m = start.clone();
        m.corrected_point = None;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.radius = 4.0;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.direction_to_next = 90.0;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.direction_diff = 1.0;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.way_nearest[0].radius = 9.0;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.name = "via1".into();
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        let mut m = start.clone();
        m.index_in_track = 99;
        assert_eq!(base_m, mk(&m, &end, false, None, None));
        // Swapping endpoints changes the directed leg.
        assert_ne!(base_m, mk(&end, &start, false, None, None));

        // Effective heading: only leg 0 with a heading set differs.
        assert_eq!(base_m, mk(&start, &end, true, None, None));
        assert_ne!(base_m, mk(&start, &end, true, Some(90), None));
        assert_ne!(
            mk(&start, &end, true, Some(90), None),
            mk(&start, &end, true, Some(180), None)
        );
        // Reference nodes for alternatives are part of the key.
        assert_ne!(base_m, mk(&start, &end, false, None, Some(&[1, 2, 3])));
        assert_eq!(
            mk(&start, &end, false, None, Some(&[3, 1, 2])),
            mk(&start, &end, false, None, Some(&[1, 2, 3]))
        );

        // Every nogo field is part of the key.
        let nogo = NogoArea::polygon(
            "n",
            vec![RawCoord::new(10, 20), RawCoord::new(30, 20), RawCoord::new(30, 40)],
            true,
            Some(2.0),
        );
        let base_n = key(&base_cfg, std::slice::from_ref(&nogo));
        let mut n = nogo.clone();
        n.name = "other".into();
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.center = RawCoord::new(11, 20);
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.radius += 1.0;
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.weight = None;
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.weight = Some(3.0);
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.polygon.as_mut().unwrap().closed = false;
        assert_ne!(base_n, key(&base_cfg, &[n]));
        let mut n = nogo.clone();
        n.polygon.as_mut().unwrap().points[0] = RawCoord::new(11, 20);
        assert_ne!(base_n, key(&base_cfg, &[n]));
        assert_eq!(base_n, key(&base_cfg, &[nogo]));
        assert_ne!(base_n, key(&base_cfg, &[]));
        assert!(base.heap_bytes() > 0);
    }
}

//! Path cost models (`StdModel`, `KinematicModel`, `KinematicNoCostModel`) and
//! `advance_link` matching `OsmPath`, `StdPath`, and `KinematicPath`.

use std::sync::Arc;

use brouter_expressions::{CompiledProfile, NodeEvaluator, WayEvaluator};
use brouter_mapaccess::{GraphArena, LinkId, NodeId, TransferNode, decode_geometry, is_turn_forbidden};
use brouter_util::{RawCoord, calc_angle, lon_lat_to_meter_scales};

use crate::config::SearchContext;
use crate::track::{MessageData, OsmTrack, PathElement};

const GRAVITY: f64 = 9.81;
const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

const PATH_START_BIT: u8 = 1;
const CAN_LEAVE_DESTINATION_BIT: u8 = 2;
const IS_ON_DESTINATION_BIT: u8 = 4;
const HAD_DESTINATION_START_BIT: u8 = 8;

/// Static-dispatch path model enum (idiomatic replacement for `Class.forName(modelClass)`).
#[derive(Debug, Clone)]
pub enum PathModel {
    Std,
    Kinematic(KinematicParams),
    KinematicNoCost(KinematicParams),
}

impl PathModel {
    pub fn from_profile(profile: &CompiledProfile) -> Self {
        match profile.model_class.as_deref() {
            Some(c) if c.contains("KinematicNoCostModel") => {
                Self::KinematicNoCost(KinematicParams::from_profile(profile))
            }
            Some(c) if c.contains("KinematicModel") => {
                Self::Kinematic(KinematicParams::from_profile(profile))
            }
            _ => Self::Std,
        }
    }

    pub fn is_kinematic(&self) -> bool {
        matches!(self, Self::Kinematic(_) | Self::KinematicNoCost(_))
    }
}

/// Physics parameters for `KinematicModel` / `KinematicNoCostModel`.
#[derive(Debug, Clone)]
pub struct KinematicParams {
    pub turn_angle_decay_time: f64,
    pub f_roll: f64,
    pub f_air: f64,
    pub f_recup: f64,
    pub p_standby: f64,
    pub outside_temp: f64,
    pub recup_efficiency: f64,
    pub total_weight: f64,
    pub vmax: f64,
    pub left_way_speed: f64,
    pub right_way_speed: f64,
    pub pw: f64,
    pub cost0: f64,
}

impl KinematicParams {
    pub fn from_profile(profile: &CompiledProfile) -> Self {
        let turn_angle_decay_time = f64::from(profile.global_var("turnAngleDecayTime", 5.0));
        let f_roll = f64::from(profile.global_var("f_roll", 232.0));
        let f_air = f64::from(profile.global_var("f_air", 0.4));
        let f_recup = f64::from(profile.global_var("f_recup", 400.0));
        let p_standby = f64::from(profile.global_var("p_standby", 250.0));
        let outside_temp = f64::from(profile.global_var("outside_temp", 20.0));
        let recup_efficiency = f64::from(profile.global_var("recup_efficiency", 0.7));
        let total_weight = f64::from(profile.global_var("totalweight", 1640.0));
        let vmax = f64::from(profile.global_var("vmax", 80.0)) / 3.6;
        let left_way_speed = f64::from(profile.global_var("leftWaySpeed", 12.0)) / 3.6;
        let right_way_speed = f64::from(profile.global_var("rightWaySpeed", 12.0)) / 3.6;

        let pw = 2.0 * f_air * vmax * vmax * vmax - p_standby;
        let cost0 = (pw + p_standby) / vmax + f_roll + f_air * vmax * vmax;
        Self {
            turn_angle_decay_time,
            f_roll,
            f_air,
            f_recup,
            p_standby,
            outside_temp,
            recup_efficiency,
            total_weight,
            vmax,
            left_way_speed,
            right_way_speed,
            pw,
            cost0,
        }
    }

    pub fn effective_speed_limit(&self, way_max_kmh: f32, way_min_kmh: f32) -> f64 {
        let min_s = f64::from(way_min_kmh) / 3.6;
        let espeed = min_s.max(self.vmax);
        let max_s = f64::from(way_max_kmh) / 3.6;
        max_s.min(espeed)
    }

    pub fn breaking_speed(&self, vl: f64) -> f64 {
        let mut v = vl * 0.8;
        let pw2 = self.pw + self.p_standby;
        let e = self.recup_efficiency;
        let x0 = pw2 / vl + self.f_air * e * vl * vl + (1.0 - e) * self.f_roll;
        for _ in 0..5 {
            let v2 = v * v;
            let x = pw2 / v + self.f_air * e * v2 - x0;
            let dx = 2.0 * e * self.f_air * v - pw2 / v2;
            if dx != 0.0 {
                v -= x / dx;
            }
        }
        v.max(0.1)
    }
}

/// Pre-evaluated outgoing branch geometry at a junction (used by `KinematicModel`).
#[derive(Debug, Clone, Copy)]
pub struct PrePath {
    pub angle: f64,
    pub priority_classifier: i32,
    pub classifier_mask: i32,
}

/// Model-specific mutable state carried along a search path.
#[derive(Debug, Clone)]
pub enum ModelState {
    Std {
        ehbd: i32,
        ehbu: i32,
        total_time: f32,
        total_energy: f32,
        elevation_buffer: f32,
        uphill_cost_div: i32,
        downhill_cost_div: i32,
    },
    Kinematic {
        ekin: f64,
        total_time: f64,
        total_energy: f64,
        floating_angle_left: f32,
        floating_angle_right: f32,
    },
}

impl ModelState {
    pub fn new(model: &PathModel) -> Self {
        match model {
            PathModel::Std => Self::Std {
                ehbd: 0,
                ehbu: 0,
                total_time: 0.0,
                total_energy: 0.0,
                elevation_buffer: 0.0,
                uphill_cost_div: 0,
                downhill_cost_div: 0,
            },
            PathModel::Kinematic(_) | PathModel::KinematicNoCost(_) => Self::Kinematic {
                ekin: 0.0,
                total_time: 0.0,
                total_energy: 0.0,
                floating_angle_left: 0.0,
                floating_angle_right: 0.0,
            },
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Std {
                ehbd,
                ehbu,
                total_time,
                total_energy,
                elevation_buffer,
                uphill_cost_div,
                downhill_cost_div,
            } => {
                *ehbd = 0;
                *ehbu = 0;
                *total_time = 0.0;
                *total_energy = 0.0;
                *elevation_buffer = 0.0;
                *uphill_cost_div = 0;
                *downhill_cost_div = 0;
            }
            Self::Kinematic {
                ekin,
                total_time,
                total_energy,
                floating_angle_left,
                floating_angle_right,
            } => {
                *ekin = 0.0;
                *total_time = 0.0;
                *total_energy = 0.0;
                *floating_angle_left = 0.0;
                *floating_angle_right = 0.0;
            }
        }
    }

    pub fn elevation_correction(&self) -> i32 {
        match *self {
            Self::Std {
                ehbd,
                ehbu,
                downhill_cost_div,
                uphill_cost_div,
                ..
            } => {
                (if downhill_cost_div > 0 {
                    ehbd / downhill_cost_div
                } else {
                    0
                }) + (if uphill_cost_div > 0 {
                    ehbu / uphill_cost_div
                } else {
                    0
                })
            }
            Self::Kinematic { .. } => 0,
        }
    }

    pub fn total_time(&self) -> f64 {
        match *self {
            Self::Std { total_time, .. } => f64::from(total_time),
            Self::Kinematic { total_time, .. } => total_time,
        }
    }

    pub fn total_energy(&self) -> f64 {
        match *self {
            Self::Std { total_energy, .. } => f64::from(total_energy),
            Self::Kinematic { total_energy, .. } => total_energy,
        }
    }
}

/// Sentinel value for `PathState::parent_idx` indicating a root start path.
pub const NO_PARENT: u32 = u32::MAX;
/// Sentinel for absent `NodeId` in compact `PathState` slots.
pub const NO_NODE: u32 = u32::MAX;
/// Sentinel for absent `LinkId` in compact `PathState` slots.
pub const NO_LINK: u32 = u32::MAX;

/// Compact 12-byte parent-pointer record for closed A\* states.
///
/// Storing closed search states here instead of retaining full ~104-byte `PathState`
/// structs lets `run_astar` recycle open-frontier slots and cut A\* state RAM by ~5–8×.
#[derive(Debug, Clone, Copy)]
pub struct TraceNode {
    pub parent: u32,
    pub target: NodeId,
    pub cost: i32,
}

/// Detail-mode-only fields boxed off `PathState` so Pass 1 / Pass 2 states stay compact.
#[derive(Debug, Clone, Default)]
pub struct PathDetail {
    /// Chain of path elements back to start (only populated in `detail_mode`).
    pub parent: Option<Arc<ChainNode>>,
    /// Message for the final segment ending at `target_node`.
    pub message: Option<MessageData>,
    /// Message captured on the first section (`nsection == 0`) for voice-hint detour branches.
    pub first_section_message: Option<MessageData>,
}

/// A search state at the end of a directed link in the A\* open set.
#[derive(Debug, Clone)]
pub struct PathState {
    pub cost: i32,
    pub airdistance: i32,
    source_node_raw: u32,
    pub target_node: NodeId,
    link_raw: u32,
    pub tree_depth: u32,
    /// Parent index in `run_astar`'s `paths` arena (`NO_PARENT` for start paths, used when `!detail_mode`).
    pub parent_idx: u32,
    pub origin_lon: i32,
    pub origin_lat: i32,
    pub last_classifier: f32,
    pub last_initial_cost: f32,
    pub priority_classifier: i32,
    pub selev: i16,
    pub bitfield: u8,
    /// Whether this step snapped onto the destination endpoint within the 1.5 m snap radius.
    pub snapped_endpoint: bool,
    pub model_state: ModelState,
    /// Detail-pass chain & message telemetry (`None` during Pass 1 and Pass 2).
    pub detail: Option<Box<PathDetail>>,
}

/// Immutable persistent linked-list node for O(1) parent sharing during A\* search.
#[derive(Debug, Clone)]
pub struct ChainNode {
    pub elem: PathElement,
    pub parent: Option<Arc<ChainNode>>,
}

impl PathState {
    pub fn seed(target_node: NodeId, selev: i16, model: &PathModel) -> Self {
        Self {
            cost: 0,
            airdistance: 0,
            source_node_raw: NO_NODE,
            target_node,
            link_raw: NO_LINK,
            tree_depth: 0,
            parent_idx: NO_PARENT,
            origin_lon: -1,
            origin_lat: -1,
            last_classifier: 0.0,
            last_initial_cost: 0.0,
            priority_classifier: 0,
            selev,
            bitfield: PATH_START_BIT,
            snapped_endpoint: false,
            model_state: ModelState::new(model),
            detail: None,
        }
    }

    #[inline]
    pub fn source_node(&self) -> Option<NodeId> {
        (self.source_node_raw != NO_NODE).then_some(NodeId(self.source_node_raw))
    }

    #[inline]
    pub fn link_id(&self) -> Option<LinkId> {
        (self.link_raw != NO_LINK).then_some(LinkId(self.link_raw))
    }

    #[inline]
    pub fn take_detour_message(&mut self) -> Option<MessageData> {
        let d = self.detail.as_mut()?;
        d.first_section_message.take().or_else(|| d.message.take())
    }

    #[inline]
    pub fn get_bit(&self, mask: u8) -> bool {
        (self.bitfield & mask) != 0
    }

    #[inline]
    pub fn set_bit(&mut self, mask: u8, val: bool) {
        if val {
            self.bitfield |= mask;
        } else {
            self.bitfield &= !mask;
        }
    }

    #[inline]
    pub fn did_enter_destination_area(&self) -> bool {
        !self.get_bit(HAD_DESTINATION_START_BIT) && self.get_bit(IS_ON_DESTINATION_BIT)
    }

    /// Domination test matching `StdPath.definitlyWorseThan` / `KinematicPath.definitlyWorseThan`.
    pub fn definitely_worse_than(&self, other: &Self) -> bool {
        match (&self.model_state, &other.model_state) {
            (
                ModelState::Std {
                    ehbd: e_d1,
                    ehbu: e_u1,
                    downhill_cost_div: d1,
                    uphill_cost_div: u1,
                    ..
                },
                ModelState::Std {
                    ehbd: e_d2,
                    ehbu: e_u2,
                    downhill_cost_div: d2,
                    uphill_cost_div: u2,
                    ..
                },
            ) => {
                let mut c = other.cost;
                if *d2 > 0 {
                    let delta = e_d2 / *d2 - if *d1 > 0 { e_d1 / *d1 } else { 0 };
                    if delta > 0 {
                        c += delta;
                    }
                }
                if *u2 > 0 {
                    let delta = e_u2 / *u2 - if *u1 > 0 { e_u1 / *u1 } else { 0 };
                    if delta > 0 {
                        c += delta;
                    }
                }
                self.cost > c
            }
            (ModelState::Kinematic { .. }, ModelState::Kinematic { .. }) => {
                self.cost > other.cost + 100
            }
            _ => self.cost > other.cost,
        }
    }

    /// Materializes this path chain into an `OsmTrack` in forward order (`start -> end`).
    ///
    /// In detail mode, when `self.snapped_endpoint` is true, `self.parent` already terminates
    /// at the snapped destination crosspoint — we do NOT append the underlying graph target
    /// beyond the destination (matching upstream `OsmPath` / `RoutingEngine.compileTrack`).
    pub fn compile_track(&self, arena: &GraphArena, detail_mode: bool) -> OsmTrack {
        let mut nodes = Vec::new();
        let target = arena.node(self.target_node);
        let mut cur = self.detail.as_ref().and_then(|d| d.parent.clone());
        if !(detail_mode && self.snapped_endpoint) {
            let target_already = cur.as_ref().is_some_and(|p| p.elem.coord == target.coord);
            if !target_already {
                nodes.push(PathElement::new(
                    target.coord,
                    target.selev,
                    self.cost,
                    self.detail.as_ref().and_then(|d| d.message.clone()),
                ));
            }
        }
        while let Some(node) = cur {
            nodes.push(node.elem.clone());
            cur = node.parent.clone();
        }
        nodes.reverse();
        let mut track = OsmTrack::new("brouter");
        track.cost = self.cost;
        track.nodes = nodes;
        track.build_indices();
        track
    }

    /// Materializes a non-detail (`detail_mode == false`) track directly from compact 12-byte
    /// `TraceNode` records without retaining full `PathState` structs or allocating `Arc<ChainNode>`.
    pub fn compile_track_from_trace(
        trace: &[TraceNode],
        end_idx: usize,
        arena: &GraphArena,
    ) -> OsmTrack {
        let mut nodes = Vec::new();
        let mut cur_idx = end_idx;
        let final_cost = trace[end_idx].cost;
        loop {
            let t = trace[cur_idx];
            let target = arena.node(t.target);
            nodes.push(PathElement::new(target.coord, target.selev, t.cost, None));
            if t.parent == NO_PARENT {
                break;
            }
            cur_idx = t.parent as usize;
        }
        nodes.reverse();
        let mut track = OsmTrack::new("brouter");
        track.cost = final_cost;
        track.nodes = nodes;
        track.build_indices();
        track
    }

    /// Materializes a non-detail (`detail_mode == false`) track directly from `paths` via `parent_idx`
    /// without allocating any `Arc<ChainNode>` during search.
    pub fn compile_track_from_paths(
        paths: &[Self],
        end_idx: usize,
        arena: &GraphArena,
    ) -> OsmTrack {
        let mut nodes = Vec::new();
        let mut cur_idx = end_idx;
        let final_cost = paths[end_idx].cost;
        loop {
            let p = &paths[cur_idx];
            let target = arena.node(p.target_node);
            nodes.push(PathElement::new(target.coord, target.selev, p.cost, None));
            if p.parent_idx == NO_PARENT {
                if let Some(src_id) = p.source_node() {
                    let src = arena.node(src_id);
                    if src.coord != target.coord {
                        nodes.push(PathElement::new(src.coord, src.selev, 0, None));
                    }
                }
                break;
            }
            cur_idx = p.parent_idx as usize;
        }
        nodes.reverse();
        let mut track = OsmTrack::new("brouter");
        track.cost = final_cost;
        track.nodes = nodes;
        track.build_indices();
        track
    }
}

#[inline]
fn interpolate_ele(e1: i16, e2: i16, fraction: f64) -> i16 {
    if e1 == i16::MIN || e2 == i16::MIN {
        i16::MIN
    } else {
        (f64::from(e1) * (1.0 - fraction) + f64::from(e2) * fraction) as i16
    }
}

/// Expands `origin` across `link_id`, computing all way, turn, elevation, nogo, and node costs.
/// Returns `None` if the transition is forbidden or exceeds cost limits.
#[allow(clippy::too_many_arguments)]
pub fn advance_link(
    origin: &PathState,
    link_id: LinkId,
    arena: &GraphArena,
    model: &PathModel,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    ref_track: Option<&OsmTrack>,
    pre_paths: &[PrePath],
    detail_mode: bool,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState> {
    let source_id = origin.target_node;
    let link = arena.link(link_id);
    let target_id = link.target(source_id);
    let is_reverse = link.is_reverse(source_id);

    let source_node = arena.node(source_id);
    let target_node = arena.node(target_id);

    let desc = arena.link_description(link)?;

    // Only allocate persistent ChainNode in detail mode; Pass 1/2 link via `parent_idx`
    let mut parent_chain = if detail_mode {
        let origin_detail = origin.detail.as_deref();
        Some(Arc::new(ChainNode {
            elem: PathElement::new(
                source_node.coord,
                source_node.selev,
                origin.cost,
                origin_detail.and_then(|d| d.message.clone()),
            ),
            parent: origin_detail.and_then(|d| d.parent.clone()),
        }))
    } else {
        None
    };

    let mut path = PathState {
        cost: origin.cost,
        airdistance: 0,
        source_node_raw: source_id.0,
        target_node: target_id,
        link_raw: link_id.0,
        tree_depth: origin.tree_depth + 1,
        parent_idx: NO_PARENT,
        origin_lon: origin.origin_lon,
        origin_lat: origin.origin_lat,
        last_classifier: origin.last_classifier,
        last_initial_cost: origin.last_initial_cost,
        priority_classifier: origin.priority_classifier,
        selev: origin.selev,
        bitfield: origin.bitfield,
        snapped_endpoint: false,
        model_state: origin.model_state.clone(),
        detail: if detail_mode {
            Some(Box::new(PathDetail {
                parent: None,
                message: Some(MessageData::default()),
                first_section_message: None,
            }))
        } else {
            None
        },
    };

    let wb = way_eval.evaluate_by_id(
        ctx.inverse_direction ^ is_reverse,
        arena.generation(),
        link.desc_id(),
        desc,
    );
    let cost_factor = wb.cost_factor;
    let is_traffic_backbone = path.cost == 0 && wb.is_traffic_backbone > 0.0;
    let last_prio = path.priority_classifier;
    path.priority_classifier = wb.priority_classifier as i32;

    // Initial cost on classifier change
    let new_classifier = wb.initial_classifier;
    let new_initial_cost = wb.initial_cost;
    let classifier_diff = new_classifier - path.last_classifier;
    if new_classifier != 0.0 && path.last_classifier != 0.0 && classifier_diff.abs() > 0.0005 {
        let ic = if ctx.inverse_direction {
            path.last_initial_cost
        } else {
            new_initial_cost
        };
        if ic >= 1_000_000.0 {
            return None;
        }
        let iic = ic as i32;
        if let Some(m) = path.detail.as_mut().and_then(|d| d.message.as_mut()) {
            m.linkinitcost += iic;
        }
        path.cost += iic;
    }
    path.last_classifier = new_classifier;
    path.last_initial_cost = new_initial_cost;

    // Destination-only access logic (bit 64 in classifier_mask)
    let classifier_mask = wb.classifier_mask as i32;
    let new_dest = (classifier_mask & 64) != 0;
    let old_dest = path.get_bit(IS_ON_DESTINATION_BIT);
    if path.get_bit(PATH_START_BIT) {
        path.set_bit(PATH_START_BIT, false);
        path.set_bit(CAN_LEAVE_DESTINATION_BIT, new_dest);
        path.set_bit(HAD_DESTINATION_START_BIT, new_dest);
    } else if old_dest && !new_dest {
        if path.get_bit(CAN_LEAVE_DESTINATION_BIT) {
            path.set_bit(CAN_LEAVE_DESTINATION_BIT, false);
        } else {
            return None;
        }
    }
    path.set_bit(IS_ON_DESTINATION_BIT, new_dest);

    // Decode intermediate shape points
    transfer_buf.clear();
    if let Some(geom) = arena.link_geometry(link) {
        decode_geometry(
            geom,
            source_node.coord,
            source_node.selev,
            target_node.coord,
            target_node.selev,
            is_reverse,
            transfer_buf,
        )
        .ok()?;
    }

    let mut lon0 = origin.origin_lon;
    let mut lat0 = origin.origin_lat;
    let mut lon1 = source_node.coord.ilon;
    let mut lat1 = source_node.coord.ilat;
    let mut ele1 = origin.selev;
    let mut link_dist_total = 0i32;
    let mut nogo_cost = 0.0f64;

    let n_sections = transfer_buf.len() + 1;
    let way_desc_str = if detail_mode {
        Some(
            ctx.profile
                .lookups
                .way
                .key_value_description(is_reverse, desc),
        )
    } else {
        None
    };

    for nsection in 0..n_sections {
        path.origin_lon = lon1;
        path.origin_lat = lat1;

        let (lon2, lat2, origin_ele2) = if nsection < transfer_buf.len() {
            let tn = transfer_buf[nsection];
            (tn.coord.ilon, tn.coord.ilat, tn.selev)
        } else {
            (target_node.coord.ilon, target_node.coord.ilat, target_node.selev)
        };
        let mut ele2 = origin_ele2;

        let mut is_startpoint = lon0 == -1 && lat0 == -1;

        // Turn restriction check on first section (skipped in detail mode so voice hints work)
        if nsection == 0
            && ctx.config.consider_turn_restrictions
            && !detail_mode
            && !is_startpoint
            && source_node.has_restrictions()
        {
            let restrictions = arena.node_restrictions(source_id);
            let bike_or_foot = ctx.config.bike_mode || ctx.config.foot_mode;
            let forbidden = if ctx.inverse_direction {
                is_turn_forbidden(
                    restrictions,
                    lon2,
                    lat2,
                    lon0,
                    lat0,
                    bike_or_foot,
                    ctx.config.car_mode,
                )
            } else {
                is_turn_forbidden(
                    restrictions,
                    lon0,
                    lat0,
                    lon2,
                    lat2,
                    bike_or_foot,
                    ctx.config.car_mode,
                )
            };
            if forbidden {
                return None;
            }
        }

        // Rotate MessageData per section in detail mode
        if detail_mode
            && let Some(d) = path.detail.as_mut()
            && d.message.as_ref().is_some_and(|m| m.way_key_values.is_some())
        {
            if let Some(prev_node) = parent_chain.take() {
                let mut updated = (*prev_node).clone();
                updated.elem.message = d.message.take();
                parent_chain = Some(Arc::new(updated));
            }
            d.message = Some(MessageData::default());
        }

        let mut seg = ctx.calc_distance(lon1, lat1, lon2, lat2, nogo_cost);
        nogo_cost = seg.nogo_cost;

        let mut stop_at_endpoint = false;
        if seg.shortest_match {
            if ctx.is_endpoint {
                stop_at_endpoint = true;
                ele2 = interpolate_ele(ele1, ele2, seg.way_fraction);
            } else {
                // Start snap inside this link: reset cost/state
                path.cost = 0;
                path.model_state.reset();
                lon0 = -1;
                lat0 = -1;
                is_startpoint = true;

                if detail_mode {
                    if seg.way_fraction > 0.0 {
                        ele1 = interpolate_ele(ele1, ele2, 1.0 - seg.way_fraction);
                        parent_chain = Some(Arc::new(ChainNode {
                            elem: PathElement::new(seg.shortest_coord, ele1, 0, None),
                            parent: None,
                        }));
                    } else {
                        parent_chain = None;
                    }
                }

                if ctx.check_pending_endpoint() {
                    seg = ctx.calc_distance(
                        seg.shortest_coord.ilon,
                        seg.shortest_coord.ilat,
                        lon2,
                        lat2,
                        nogo_cost,
                    );
                    nogo_cost = seg.nogo_cost;
                    if seg.shortest_match {
                        stop_at_endpoint = true;
                        ele2 = interpolate_ele(ele1, ele2, seg.way_fraction);
                    }
                }
            }
        }

        let dist = seg.dist_m;
        if let Some(m) = path.detail.as_mut().and_then(|d| d.message.as_mut()) {
            m.linkdist += dist;
        }
        link_dist_total += dist;

        if is_startpoint {
            if ctx.start_direction_valid {
                if let Some(sd) = ctx.start_direction {
                    let dir = f64::from(sd) * DEG_TO_RAD;
                    let [lon2m, lat2m] = lon_lat_to_meter_scales(lat1);
                    lon0 = lon1 - (1000.0 * dir.sin() / lon2m) as i32;
                    lat0 = lat1 - (1000.0 * dir.cos() / lat2m) as i32;
                }
            } else {
                lon0 = lon1 - (lon2 - lon1);
                lat0 = lat1 - (lat2 - lat1);
            }
        }

        let ang = calc_angle(lon0, lat0, lon1, lat1, lon2, lat2);
        let angle = ang.angle_deg;
        let cosangle = ang.cos_angle;

        let mut delta_h = 0.0;
        if ele2 == i16::MIN {
            ele2 = ele1;
        }
        if ele1 != i16::MIN {
            delta_h = f64::from(i32::from(ele2) - i32::from(ele1)) / 4.0;
            if ctx.inverse_direction {
                delta_h = -delta_h;
            }
        }
        let elevation = if ele2 == i16::MIN {
            100.0
        } else {
            f64::from(ele2) / 4.0
        };

        let mut section_cost = match (&mut path.model_state, model) {
            (
                ModelState::Std {
                    ehbd,
                    ehbu,
                    total_time,
                    total_energy,
                    elevation_buffer,
                    uphill_cost_div,
                    downhill_cost_div,
                },
                PathModel::Std,
            ) => process_std_section(
                &ctx.config,
                &ctx.profile,
                arena.node_description(source_node),
                wb,
                dist,
                delta_h,
                angle,
                cosangle,
                nsection,
                last_prio,
                detail_mode,
                ehbd,
                ehbu,
                total_time,
                total_energy,
                elevation_buffer,
                uphill_cost_div,
                downhill_cost_div,
                path.detail.as_mut().and_then(|d| d.message.as_mut()),
            ),
            (
                ModelState::Kinematic {
                    ekin,
                    total_time,
                    total_energy,
                    floating_angle_left,
                    floating_angle_right,
                },
                PathModel::Kinematic(km) | PathModel::KinematicNoCost(km),
            ) => {
                let no_cost = matches!(model, PathModel::KinematicNoCost(_));
                process_kinematic_section(
                    km,
                    ctx.inverse_direction,
                    wb,
                    f64::from(dist),
                    delta_h,
                    elevation,
                    angle,
                    cosangle,
                    is_startpoint,
                    nsection,
                    last_prio,
                    path.priority_classifier,
                    classifier_mask,
                    pre_paths,
                    no_cost,
                    ekin,
                    total_time,
                    total_energy,
                    floating_angle_left,
                    floating_angle_right,
                    path.detail.as_mut().and_then(|d| d.message.as_mut()),
                )
            }
            _ => return None,
        };

        if section_cost < 0.0
            || (cost_factor > 9998.0 && !detail_mode)
            || section_cost + f64::from(path.cost) >= 2_000_000_000.0
        {
            return None;
        }
        if is_traffic_backbone {
            section_cost = 0.0;
        }
        path.cost += section_cost as i32;

        if let Some(d) = path.detail.as_mut()
            && let Some(m) = d.message.as_mut()
        {
            m.turnangle = angle as f32;
            m.time = path.model_state.total_time() as f32;
            m.energy = path.model_state.total_energy() as f32;
            m.priorityclassifier = path.priority_classifier;
            m.classifiermask = classifier_mask;
            m.lon = lon2;
            m.lat = lat2;
            m.ele = origin_ele2;
            m.way_key_values = way_desc_str.clone();
            if nsection == 0 {
                d.first_section_message = Some(m.clone());
            }
        }

        if stop_at_endpoint {
            if nogo_cost < 0.0 || nogo_cost + f64::from(path.cost) >= 2_000_000_000.0 {
                return None;
            }
            path.cost += nogo_cost as i32;
            path.snapped_endpoint = true;
            if let Some(d) = path.detail.as_mut() {
                let ep_elem = PathElement::new(
                    seg.shortest_coord,
                    origin_ele2,
                    path.cost,
                    d.message.clone(),
                );
                d.parent = Some(Arc::new(ChainNode {
                    elem: ep_elem,
                    parent: parent_chain,
                }));
            }
            path.selev = ele2;
            return Some(path);
        }

        if nsection + 1 == n_sections {
            // Reference track penalty for alternative routes
            if let Some(rt) = ref_track
                && rt.contains_node(target_node.coord.pack_id())
                    && rt.contains_node(source_node.coord.pack_id())
                {
                    path.cost += link_dist_total;
                }
            path.selev = ele2;
            break;
        }

        if detail_mode {
            parent_chain = Some(Arc::new(ChainNode {
                elem: PathElement::new(RawCoord::new(lon2, lat2), origin_ele2, path.cost, None),
                parent: parent_chain,
            }));
        }
        lon0 = lon1;
        lat0 = lat1;
        lon1 = lon2;
        lat1 = lat2;
        ele1 = ele2;
    }

    if nogo_cost < 0.0 || nogo_cost + f64::from(path.cost) >= 2_000_000_000.0 {
        return None;
    }
    path.cost += nogo_cost as i32;

    // Target node cost evaluation
    if let Some(node_desc) = arena.node_description(target_node) {
        let node_access_granted = !model.is_kinematic() && wb.node_access_granted != 0.0;
        let nb = node_eval.evaluate(node_access_granted, node_desc, Some(way_eval.current_outputs()));
        if nb.initial_cost >= 1_000_000.0 {
            return None;
        }
        if f64::from(nb.initial_cost) + f64::from(path.cost) >= 2_000_000_000.0 {
            return None;
        }
        if let (
            ModelState::Kinematic { ekin, .. },
            PathModel::Kinematic(km) | PathModel::KinematicNoCost(km),
        ) = (&mut path.model_state, model)
        {
            let node_speed_ms = f64::from(nb.max_speed.max(0.0)) / 3.6;
            let e_cap = 0.5 * km.total_weight * node_speed_ms * node_speed_ms;
            if *ekin > e_cap {
                *ekin = e_cap;
            }
            if let Some(m) = path.detail.as_mut().and_then(|d| d.message.as_mut()) {
                m.vnode1 = (f64::from(nb.max_speed) + 0.5) as i32;
            }
        }
        if let Some(m) = path.detail.as_mut().and_then(|d| d.message.as_mut()) {
            m.linknodecost += nb.initial_cost as i32;
            m.node_key_values = Some(
                ctx.profile
                    .lookups
                    .node
                    .key_value_description(node_access_granted, node_desc),
            );
        }
        path.cost += nb.initial_cost as i32;
    }

    if let Some(d) = path.detail.as_mut() {
        d.parent = parent_chain;
    }
    Some(path)
}

#[allow(clippy::too_many_arguments)]
fn process_std_section(
    cfg: &crate::config::RoutingConfig,
    profile: &CompiledProfile,
    source_node_desc: Option<&[u8]>,
    wb: brouter_expressions::WayBuiltins,
    dist: i32,
    delta_h: f64,
    angle: f64,
    cosangle: f64,
    nsection: usize,
    old_prio: i32,
    detail_mode: bool,
    ehbd: &mut i32,
    ehbu: &mut i32,
    total_time: &mut f32,
    total_energy: &mut f32,
    elevation_buffer: &mut f32,
    uphill_cost_div: &mut i32,
    downhill_cost_div: &mut i32,
    mut message: Option<&mut MessageData>,
) -> f64 {
    let turncostbase = wb.turn_cost;
    let uphillcutoff = wb.uphill_cutoff * 10_000.0;
    let downhillcutoff = wb.downhill_cutoff * 10_000.0;
    let uphillmaxslope = wb.uphill_max_slope * 10_000.0;
    let downhillmaxslope = wb.downhill_max_slope * 10_000.0;
    let cf = wb.cost_factor;
    let cfup = if wb.uphill_cost_factor == 0.0 {
        cf
    } else {
        wb.uphill_cost_factor
    };
    let cfdown = if wb.downhill_cost_factor == 0.0 {
        cf
    } else {
        wb.downhill_cost_factor
    };

    *downhill_cost_div = wb.downhill_cost as i32;
    if *downhill_cost_div > 0 {
        *downhill_cost_div = 1_000_000 / *downhill_cost_div;
    }
    let mut downhill_max_slope_div = wb.downhill_max_slope_cost as i32;
    if downhill_max_slope_div > 0 {
        downhill_max_slope_div = 1_000_000 / downhill_max_slope_div;
    } else {
        downhill_max_slope_div = *downhill_cost_div;
    }

    *uphill_cost_div = wb.uphill_cost as i32;
    if *uphill_cost_div > 0 {
        *uphill_cost_div = 1_000_000 / *uphill_cost_div;
    }
    let mut uphill_max_slope_div = wb.uphill_max_slope_cost as i32;
    if uphill_max_slope_div > 0 {
        uphill_max_slope_div = 1_000_000 / uphill_max_slope_div;
    } else {
        uphill_max_slope_div = *uphill_cost_div;
    }

    let mut turncost = ((1.0 - cosangle) * f64::from(turncostbase) + 0.2) as i32;

    // Bike crossing penalty (matches StdPath lines 94-140)
    let new_prio = wb.priority_classifier as i32;
    if cfg.bike_mode
        && cfg.consider_crossing
        && old_prio > 0
        && nsection == 0
        && old_prio >= cfg.crossing_prio_h
        && new_prio <= cfg.crossing_prio_l
        && let Some(ndesc) = source_node_desc {
            let nag = wb.node_access_granted != 0.0;
            let node_tags = profile.lookups.node.key_value_description(nag, ndesc);
            if let Some(pos) = node_tags.find("estimated_crossing_class=")
                && let Some(ch) = node_tags[pos + 25..].chars().next()
                    && let Some(class_idx) = ch.to_digit(10).and_then(|d| d.checked_sub(1)) {
                        let ci = class_idx as usize;
                        if ci < 6 {
                            if angle < 0.0 {
                                turncost += cfg.cost_to_left_from_h[ci];
                            } else if angle > 0.0 {
                                turncost += cfg.cost_to_right_from_h[ci];
                            }
                        }
                    }
        }

    if let Some(m) = message.as_deref_mut() {
        m.linkturncost += turncost;
        m.turnangle = angle as f32;
    }

    let mut section_cost = f64::from(turncost);

    // Elevation hysteresis buffers (in micrometers; widen delta_h_micros to avoid i32::MIN negation overflow,
    // and match Java's f32 intermediate rounding).
    let delta_h_micros = (1_000_000.0 * delta_h) as f32;
    *ehbd = (*ehbd as f32 - delta_h_micros - (dist as f32) * downhillcutoff)
        .clamp(i32::MIN as f32, i32::MAX as f32) as i32;
    *ehbu = (*ehbu as f32 + delta_h_micros - (dist as f32) * uphillcutoff)
        .clamp(i32::MIN as f32, i32::MAX as f32) as i32;

    let mut downweight = 0.0f32;
    if *ehbd > cfg.elevation_penalty_buffer {
        downweight = 1.0;
        let mut excess = *ehbd - cfg.elevation_penalty_buffer;
        let mut reduce = dist * cfg.elevation_buffer_reduce;
        if reduce > excess {
            downweight = excess as f32 / reduce as f32;
            reduce = excess;
        }
        excess = *ehbd - cfg.elevation_max_buffer;
        if reduce < excess {
            reduce = excess;
        }
        *ehbd -= reduce;
        let mut ele_cost = 0.0f32;
        if *downhill_cost_div > 0 {
            ele_cost += (reduce as f32).min(dist as f32 * downhillmaxslope) / *downhill_cost_div as f32;
        }
        if downhill_max_slope_div > 0 {
            ele_cost += (0.0f32).max(reduce as f32 - dist as f32 * downhillmaxslope)
                / downhill_max_slope_div as f32;
        }
        if ele_cost > 0.0 {
            section_cost += f64::from(ele_cost);
            if let Some(m) = message.as_deref_mut() {
                m.linkelevationcost += ele_cost as i32;
            }
        }
    } else if *ehbd < 0 {
        *ehbd = 0;
    }

    let mut upweight = 0.0f32;
    if *ehbu > cfg.elevation_penalty_buffer {
        upweight = 1.0;
        let mut excess = *ehbu - cfg.elevation_penalty_buffer;
        let mut reduce = dist * cfg.elevation_buffer_reduce;
        if reduce > excess {
            upweight = excess as f32 / reduce as f32;
            reduce = excess;
        }
        excess = *ehbu - cfg.elevation_max_buffer;
        if reduce < excess {
            reduce = excess;
        }
        *ehbu -= reduce;
        let mut ele_cost = 0.0f32;
        if *uphill_cost_div > 0 {
            ele_cost += (reduce as f32).min(dist as f32 * uphillmaxslope) / *uphill_cost_div as f32;
        }
        if uphill_max_slope_div > 0 {
            ele_cost += (0.0f32).max(reduce as f32 - dist as f32 * uphillmaxslope)
                / uphill_max_slope_div as f32;
        }
        if ele_cost > 0.0 {
            section_cost += f64::from(ele_cost);
            if let Some(m) = message.as_deref_mut() {
                m.linkelevationcost += ele_cost as i32;
            }
        }
    } else if *ehbu < 0 {
        *ehbu = 0;
    }

    let eff_cf = cfup * upweight + cf * (1.0 - upweight - downweight) + cfdown * downweight;
    if let Some(m) = message {
        m.costfactor = eff_cf;
    }
    section_cost += f64::from(dist as f32 * eff_cf + 0.5);

    // Kinematic travel time & energy estimation (detail mode only)
    if detail_mode {
        let dist_f = f64::from(dist);
        *elevation_buffer += delta_h as f32;
        let min_delta = 3.0;
        let shift = if f64::from(*elevation_buffer) > min_delta {
            -min_delta
        } else if f64::from(*elevation_buffer) < -min_delta {
            min_delta
        } else {
            0.0
        };
        let decay = (-dist_f / 100.0).exp();
        let new_eb = ((f64::from(*elevation_buffer) + shift) * decay - shift) as f32;
        let incline = f64::from(*elevation_buffer - new_eb) / dist_f;
        *elevation_buffer = new_eb;

        let mut max_speed = cfg.max_speed;
        let speed_limit = f64::from(wb.max_speed) / 3.6;
        if speed_limit > 0.0 {
            max_speed = max_speed.min(speed_limit);
        }

        let f_roll = cfg.total_mass * GRAVITY * (cfg.default_c_r + incline);
        let speed = if cfg.foot_mode {
            cfg.max_speed * (-3.5 * (incline + 0.05).abs()).exp()
        } else if cfg.bike_mode {
            solve_cubic(cfg.s_c_x, f_roll, cfg.biker_power).min(max_speed)
        } else {
            max_speed
        };

        if speed > 0.0 {
            *total_time += (dist_f / speed) as f32;
            let energy = dist_f * (cfg.s_c_x * speed * speed + f_roll);
            if energy > 0.0 {
                *total_energy += energy as f32;
            }
        }
    }

    section_cost
}

fn solve_cubic(a: f64, c: f64, d: f64) -> f64 {
    let mut v = 8.0;
    let mut finding_start = true;
    for _ in 0..10 {
        let y = (a * v * v + c) * v - d;
        if y < 0.1 {
            if finding_start {
                v *= 2.0;
                continue;
            }
            break;
        }
        finding_start = false;
        let y_prime = 3.0 * a * v * v + c;
        if y_prime != 0.0 {
            v -= y / y_prime;
        }
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn process_kinematic_section(
    km: &KinematicParams,
    inverse_direction: bool,
    wb: brouter_expressions::WayBuiltins,
    dist: f64,
    delta_h: f64,
    elevation: f64,
    angle: f64,
    cosangle: f64,
    is_startpoint: bool,
    nsection: usize,
    last_prio: i32,
    prio: i32,
    classifier_mask: i32,
    pre_paths: &[PrePath],
    no_cost: bool,
    ekin: &mut f64,
    total_time: &mut f64,
    total_energy: &mut f64,
    floating_angle_left: &mut f32,
    floating_angle_right: &mut f32,
    mut message: Option<&mut MessageData>,
) -> f64 {
    let mut extra_time = 0.0;

    if is_startpoint {
        if !inverse_direction {
            extra_time = 0.5 * (1.0 - cosangle) * 40.0;
        }
    } else {
        let mut turn_speed = 999.0;
        if km.turn_angle_decay_time != 0.0 {
            if angle < 0.0 {
                *floating_angle_left -= angle as f32;
            } else {
                *floating_angle_right += angle as f32;
            }
            let aa = floating_angle_left.max(*floating_angle_right);
            let curve_speed = if aa > 10.0 { 200.0 / f64::from(aa) } else { 20.0 };
            let dist_time = dist / curve_speed;
            let decay = (-dist_time / km.turn_angle_decay_time).exp();
            *floating_angle_left = (f64::from(*floating_angle_left) * decay) as f32;
            *floating_angle_right = (f64::from(*floating_angle_right) * decay) as f32;
            if curve_speed < 20.0 {
                turn_speed = curve_speed;
            }
        }

        if nsection == 0 {
            let mut junction_speed = 999.0;
            let mut has_left = false;
            let mut has_right = false;
            let mut has_res = false;
            for pp in pre_paths {
                if ((pp.classifier_mask ^ classifier_mask) & 8) != 0 {
                    continue;
                }
                if (pp.classifier_mask & 32) != 0 {
                    has_res = true;
                }
                if pp.priority_classifier > prio || (pp.priority_classifier == prio && prio < 20) {
                    let diff = pp.angle - angle;
                    if diff < -40.0 && diff > -140.0 {
                        has_left = true;
                    }
                    if diff > 40.0 && diff < 140.0 {
                        has_right = true;
                    }
                }
            }
            if has_left && junction_speed > km.left_way_speed {
                junction_speed = km.left_way_speed;
            }
            if has_right && junction_speed > km.right_way_speed {
                junction_speed = km.right_way_speed;
            }
            if has_res && junction_speed > 13.0 {
                junction_speed = 13.0;
            }
            if (last_prio < 20) ^ (prio < 20) {
                extra_time += 10.0;
                junction_speed = 0.0;
            }
            if last_prio != prio && (classifier_mask & 8) != 0 {
                extra_time += 2.0;
            }
            if turn_speed > junction_speed {
                turn_speed = junction_speed;
            }
            if let Some(m) = message.as_deref_mut() {
                m.vnode0 = (junction_speed * 3.6 + 0.5) as i32;
            }
        }
        let e = 0.5 * km.total_weight * turn_speed * turn_speed;
        if *ekin > e {
            *ekin = e;
        }
    }

    let tcorr = (20.0 - km.outside_temp) * 0.0035;
    let ecorr = 0.0001375 * (elevation - 100.0);
    let f_air = km.f_air * (1.0 + tcorr - ecorr);

    let fh = delta_h * km.total_weight * GRAVITY / dist;
    let eff_limit = km.effective_speed_limit(wb.max_speed, wb.min_speed);
    let emax = 0.5 * km.total_weight * eff_limit * eff_limit;
    if emax <= 0.0 {
        return -1.0;
    }
    let vb = km.breaking_speed(eff_limit);
    let elow = 0.5 * km.total_weight * vb * vb;

    let mut elapsed_time = 0.0;
    let mut dissipated_energy = 0.0;
    let mut v = (2.0 * *ekin / km.total_weight).max(0.0).sqrt();
    let mut d = dist;
    let mut iters = 0;

    while d > 0.0 && iters < 500 {
        iters += 1;
        let slow = *ekin < elow;
        let fast = *ekin >= emax;
        let etarget = if slow { elow } else { emax };
        let mut f = km.f_roll + f_air * v * v + fh;
        let f_recup = (if fast {
            -f
        } else {
            (if slow { km.f_recup } else { 0.0 }) - fh
        })
        .max(0.0);
        f += f_recup;

        let (x, delta_ekin, time_step) = if fast {
            let x = d;
            let de = x * f;
            let ts = if v > 0.01 { x / v } else { x / eff_limit };
            *ekin = etarget;
            (x, de, ts)
        } else {
            let mut de = etarget - *ekin;
            let b = 2.0 * f_air / km.total_weight;
            let x0 = if f.abs() > 1e-6 { de / f } else { d };
            let x0b = x0 * b;
            let mut x = x0 * (1.0 - x0b * (0.5 + x0b * (0.333_333_333 - x0b * 0.25)));
            let maxstep = d.min(50.0);
            if x >= maxstep || x <= 0.0 {
                x = maxstep;
                let xb = x * b;
                de = x * f * (1.0 + xb * (0.5 + xb * (0.166_666_667 + xb * 0.041_666_666_7)));
                *ekin = (*ekin + de).max(0.0);
            } else {
                *ekin = etarget;
            }
            let v2 = (2.0 * *ekin / km.total_weight).max(0.0).sqrt();
            let a = f / km.total_weight;
            let ts = if a.abs() > 1e-6 && v2 > v {
                (v2 - v) / a
            } else {
                x / v2.max(0.5)
            };
            v = v2;
            (x, de, ts)
        };
        d -= x;
        elapsed_time += time_step;
        dissipated_energy += delta_ekin - x * (fh + f_recup * km.recup_efficiency);
        let ie_recup = x * f_recup * (1.0 - km.recup_efficiency);
        let eaux = time_step * km.p_standby;
        dissipated_energy -= ie_recup.max(eaux) * 0.5;
    }

    dissipated_energy += elapsed_time * km.p_standby;
    *total_time += elapsed_time + extra_time;
    *total_energy += dissipated_energy + dist * fh;

    let distance_cost = (km.pw * elapsed_time + dissipated_energy) / km.cost0;
    let cf = wb.cost_factor;

    if let Some(m) = message {
        m.costfactor = (distance_cost / dist) as f32;
        m.vmax = (f64::from(wb.max_speed) + 0.5) as i32;
        m.vmax_explicit = (f64::from(wb.max_speed_explicit) + 0.5) as i32;
        m.vmin = (f64::from(wb.min_speed) + 0.5) as i32;
        m.extra_time = (extra_time * 1000.0) as i32;
    }

    let mut cost = if no_cost {
        0.0
    } else {
        dist * f64::from(cf) + 0.5
    };
    cost += extra_time * km.pw / km.cost0;
    cost += distance_cost;
    cost
}

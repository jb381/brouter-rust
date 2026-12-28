//! Path cost models (`StdModel`, `KinematicModel`, `KinematicNoCostModel`) and
//! `advance_link` matching `OsmPath`, `StdPath`, and `KinematicPath`.

use std::cell::Cell;

use brouter_expressions::{CompiledProfile, NodeBuiltins, NodeEvaluator, WayBuiltins, WayEvaluator};
use brouter_mapaccess::{GraphArena, LinkId, NodeId, TransferNode, decode_geometry, is_turn_forbidden};
use brouter_util::{RawCoord, calc_angle, lon_lat_to_meter_scales};

use crate::config::{SearchContext, SegmentTarget};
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

const BREAKING_SPEED_CACHE_SLOTS: usize = 16;

/// Small direct-mapped per-slot `Cell` cache for `KinematicParams::breaking_speed`.
///
/// Keyed by `vl.to_bits()` for bit-exact `f64` parity (including signed zero and NaN).
#[derive(Debug, Clone)]
struct BreakingSpeedCache {
    keys: [Cell<u64>; BREAKING_SPEED_CACHE_SLOTS],
    vals: [Cell<f64>; BREAKING_SPEED_CACHE_SLOTS],
    valid: Cell<u16>,
    physics: Cell<[u64; 4]>,
}

impl Default for BreakingSpeedCache {
    fn default() -> Self {
        Self {
            keys: std::array::from_fn(|_| Cell::new(0)),
            vals: std::array::from_fn(|_| Cell::new(0.0)),
            valid: Cell::new(0),
            physics: Cell::default(),
        }
    }
}

/// Physics parameters for `KinematicModel` / `KinematicNoCostModel`.
///
/// [`Self::breaking_speed`] invalidates its per-speed cache when its physics inputs change.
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
    breaking_speed_cache: BreakingSpeedCache,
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
            breaking_speed_cache: BreakingSpeedCache::default(),
        }
    }

    pub fn effective_speed_limit(&self, way_max_kmh: f32, way_min_kmh: f32) -> f64 {
        let min_s = f64::from(way_min_kmh) / 3.6;
        let espeed = min_s.max(self.vmax);
        let max_s = f64::from(way_max_kmh) / 3.6;
        max_s.min(espeed)
    }

    #[inline]
    pub fn breaking_speed(&self, vl: f64) -> f64 {
        // The parameters are public and can change between calls, including on a clone
        // with a populated cache. Compare the exact inputs used by compute_breaking_speed.
        let physics = [
            (self.pw + self.p_standby).to_bits(),
            self.recup_efficiency.to_bits(),
            self.f_air.to_bits(),
            self.f_roll.to_bits(),
        ];
        if self.breaking_speed_cache.physics.get() != physics {
            self.breaking_speed_cache.valid.set(0);
            self.breaking_speed_cache.physics.set(physics);
        }
        let key = vl.to_bits();
        let slot = (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60) as usize;
        let bit = 1u16 << slot;
        let valid = self.breaking_speed_cache.valid.get();
        if (valid & bit) != 0 && self.breaking_speed_cache.keys[slot].get() == key {
            return self.breaking_speed_cache.vals[slot].get();
        }
        let result = self.compute_breaking_speed(vl);
        self.breaking_speed_cache.keys[slot].set(key);
        self.breaking_speed_cache.vals[slot].set(result);
        self.breaking_speed_cache.valid.set(valid | bit);
        result
    }

    #[cold]
    fn compute_breaking_speed(&self, vl: f64) -> f64 {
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
        *self = match self {
            Self::Std { .. } => Self::new(&PathModel::Std),
            Self::Kinematic { .. } => Self::Kinematic {
                ekin: 0.0,
                total_time: 0.0,
                total_energy: 0.0,
                floating_angle_left: 0.0,
                floating_angle_right: 0.0,
            },
        };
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

/// Flat track-element and detour-message collector passed to [`advance_link`] during
/// deterministic linear detail replay (eliminates `Arc<ChainNode>` and recursive drops).
#[derive(Debug, Default)]
pub struct DetailCollector {
    /// Track elements accumulated in forward travel order across the replayed leg.
    pub nodes: Vec<PathElement>,
    /// When true, relaxes turn-restriction and `cost_factor > 9998` checks to capture off-route
    /// voice-hint detour branches (returning immediately after section 0 without pushing track nodes).
    pub permissive_detour: bool,
    /// First-section message captured for voice-hint detour branches.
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
    /// Parent index in `run_astar`'s compact `SearchTrace` arena (`NO_PARENT` for start paths).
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
    pub fn is_on_destination(&self) -> bool {
        self.get_bit(IS_ON_DESTINATION_BIT)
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
                        c = c.saturating_add(delta);
                    }
                }
                if *u2 > 0 {
                    let delta = e_u2 / *u2 - if *u1 > 0 { e_u1 / *u1 } else { 0 };
                    if delta > 0 {
                        c = c.saturating_add(delta);
                    }
                }
                self.cost > c
            }
            (ModelState::Kinematic { .. }, ModelState::Kinematic { .. }) => {
                self.cost > other.cost.saturating_add(100)
            }
            _ => self.cost > other.cost,
        }
    }
}

#[inline]
fn interpolate_ele(e1: i16, e2: i16, fraction: f64) -> i16 {
    if fraction <= 0.0 {
        e1
    } else if fraction >= 1.0 {
        e2
    } else if e1 == i16::MIN || e2 == i16::MIN {
        i16::MIN
    } else {
        (f64::from(e1) * (1.0 - fraction) + f64::from(e2) * fraction).round() as i16
    }
}

#[inline]
fn apply_nogo_cost(cost: &mut i32, nogo_cost: f64) -> bool {
    if !nogo_cost.is_finite()
        || nogo_cost < 0.0
        || nogo_cost + f64::from(*cost) >= 2_000_000_000.0
    {
        return false;
    }
    *cost += nogo_cost as i32;
    true
}

/// Precomputed link-invariant integer divisors for `StdModel` elevation hysteresis.
#[derive(Debug, Clone, Copy)]
struct StdElevationDivs {
    downhill_cost_div: i32,
    downhill_max_slope_div: i32,
    uphill_cost_div: i32,
    uphill_max_slope_div: i32,
}

impl StdElevationDivs {
    #[inline]
    fn from_way(wb: WayBuiltins) -> Self {
        let mut downhill_cost_div = wb.downhill_cost as i32;
        if downhill_cost_div > 0 {
            downhill_cost_div = 1_000_000 / downhill_cost_div;
        }
        let mut downhill_max_slope_div = wb.downhill_max_slope_cost as i32;
        if downhill_max_slope_div > 0 {
            downhill_max_slope_div = 1_000_000 / downhill_max_slope_div;
        } else {
            downhill_max_slope_div = downhill_cost_div;
        }

        let mut uphill_cost_div = wb.uphill_cost as i32;
        if uphill_cost_div > 0 {
            uphill_cost_div = 1_000_000 / uphill_cost_div;
        }
        let mut uphill_max_slope_div = wb.uphill_max_slope_cost as i32;
        if uphill_max_slope_div > 0 {
            uphill_max_slope_div = 1_000_000 / uphill_max_slope_div;
        } else {
            uphill_max_slope_div = uphill_cost_div;
        }

        Self {
            downhill_cost_div,
            downhill_max_slope_div,
            uphill_cost_div,
            uphill_max_slope_div,
        }
    }
}

/// Precomputed link-invariant speed/energy thresholds for `KinematicModel`.
#[derive(Debug, Clone, Copy)]
struct KinematicLinkParams {
    eff_limit: f64,
    emax: f64,
    elow: f64,
}

impl KinematicLinkParams {
    #[inline]
    fn from_way(km: &KinematicParams, wb: WayBuiltins) -> Option<Self> {
        let eff_limit = km.effective_speed_limit(wb.max_speed, wb.min_speed);
        let emax = 0.5 * km.total_weight * eff_limit * eff_limit;
        if emax <= 0.0 {
            return None;
        }
        let vb = km.breaking_speed(eff_limit);
        let elow = 0.5 * km.total_weight * vb * vb;
        Some(Self {
            eff_limit,
            emax,
            elow,
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum ModelLinkPrecomp {
    Std(StdElevationDivs),
    Kinematic(KinematicLinkParams),
}

impl ModelLinkPrecomp {
    #[inline]
    fn from_model(model: &PathModel, wb: WayBuiltins) -> Option<Self> {
        match model {
            PathModel::Std => Some(Self::Std(StdElevationDivs::from_way(wb))),
            PathModel::Kinematic(km) | PathModel::KinematicNoCost(km) => {
                KinematicLinkParams::from_way(km, wb).map(Self::Kinematic)
            }
        }
    }
}

/// Precomputed per-subsection geometry & distance result for hoisting across multiple A\* holders.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SectionGeoEval {
    pub lon2: i32,
    pub lat2: i32,
    pub origin_ele2: i16,
    pub dist_m: i32,
    pub way_fraction: f64,
    pub stop_at_endpoint: bool,
}

/// Link-invariant state precomputed once when expanding multiple incoming holders (`holder_buf.len() > 1`)
/// over the same outgoing link in `run_astar`.
#[derive(Debug)]
pub(crate) struct PreparedLink<'a> {
    source_id: NodeId,
    target_id: NodeId,
    link_id: LinkId,
    source_lon: i32,
    source_lat: i32,
    source_has_restrictions: bool,
    source_node_desc: Option<&'a [u8]>,
    wb: WayBuiltins,
    classifier_mask: i32,
    model_precomp: ModelLinkPrecomp,
    nogo_cost: f64,
    reached_endpoint: bool,
    ref_track_penalty: i32,
    target_node_eval: Option<NodeBuiltins>,
    sections: &'a [SectionGeoEval],
}

impl<'a> PreparedLink<'a> {
    /// Precomputes all link-invariant evaluation (way builtins, geometry decode, section distances,
    /// nogos, endpoint snap, and target node evaluation) once for a non-detail A\* expansion.
    ///
    /// Precondition: `ctx` must not have an active start-snap target (`ctx.active_target` and
    /// `ctx.pending_endpoint` must be `None`); `end_target` is strictly for endpoint snapping
    /// (`is_endpoint = true`). Start-segment matching and detail replay must use [`advance_link`].
    ///
    /// Returns `None` if the link is unconditionally forbidden/unreachable for every incoming holder.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        source_id: NodeId,
        link_id: LinkId,
        arena: &'a GraphArena,
        model: &PathModel,
        ctx: &mut SearchContext,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        ref_track: Option<&OsmTrack>,
        end_target: Option<SegmentTarget>,
        transfer_buf: &mut Vec<TransferNode>,
        section_evals: &'a mut Vec<SectionGeoEval>,
    ) -> Option<Self> {
        debug_assert!(
            ctx.active_target.is_none() && ctx.pending_endpoint.is_none(),
            "PreparedLink::prepare is strictly for non-detail A* transitions without a start target"
        );
        let link = arena.link(link_id);
        let target_id = link.target(source_id);
        let is_reverse = link.is_reverse(source_id);
        let desc = arena.link_description(link)?;

        let wb = way_eval.evaluate_by_id(
            ctx.inverse_direction ^ is_reverse,
            arena.generation(),
            link.desc_id(),
            desc,
        );
        if wb.cost_factor > 9998.0 {
            return None;
        }
        let model_precomp = ModelLinkPrecomp::from_model(model, wb)?;

        let source_node = arena.node(source_id);
        let target_node = arena.node(target_id);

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

        let is_final_link = end_target.is_some();
        if let Some(target) = end_target {
            ctx.set_waypoint(target, None, true);
        }

        section_evals.clear();
        let n_sections = transfer_buf.len() + 1;
        let mut lon1 = source_node.coord.ilon;
        let mut lat1 = source_node.coord.ilat;
        let mut nogo_cost = 0.0f64;
        let mut link_dist_total = 0i32;
        let mut reached_endpoint = false;

        for nsection in 0..n_sections {
            let (lon2, lat2, origin_ele2) = if nsection < transfer_buf.len() {
                let tn = transfer_buf[nsection];
                (tn.coord.ilon, tn.coord.ilat, tn.selev)
            } else {
                (
                    target_node.coord.ilon,
                    target_node.coord.ilat,
                    target_node.selev,
                )
            };

            let seg = ctx.calc_distance(lon1, lat1, lon2, lat2, nogo_cost);
            nogo_cost = seg.nogo_cost;
            let stop_at_endpoint = seg.shortest_match && ctx.is_endpoint;
            link_dist_total += seg.dist_m;

            section_evals.push(SectionGeoEval {
                lon2,
                lat2,
                origin_ele2,
                dist_m: seg.dist_m,
                way_fraction: seg.way_fraction,
                stop_at_endpoint,
            });

            if stop_at_endpoint {
                reached_endpoint = true;
                break;
            }
            lon1 = lon2;
            lat1 = lat2;
        }

        if is_final_link {
            ctx.unset_waypoint();
            if !reached_endpoint {
                return None;
            }
        }

        if !nogo_cost.is_finite() || nogo_cost < 0.0 {
            return None;
        }

        let target_node_eval = if !reached_endpoint
            && let Some(node_desc) = arena.node_description(target_node)
        {
            let node_access_granted = !model.is_kinematic() && wb.node_access_granted != 0.0;
            let nb =
                node_eval.evaluate(node_access_granted, node_desc, Some(way_eval.current_outputs()));
            if nb.initial_cost >= 1_000_000.0 {
                return None;
            }
            Some(nb)
        } else {
            None
        };

        let ref_track_penalty = if !reached_endpoint
            && let Some(rt) = ref_track
            && rt.contains_node(target_node.coord.pack_id())
            && rt.contains_node(source_node.coord.pack_id())
        {
            link_dist_total
        } else {
            0
        };

        Some(Self {
            source_id,
            target_id,
            link_id,
            source_lon: source_node.coord.ilon,
            source_lat: source_node.coord.ilat,
            source_has_restrictions: source_node.has_restrictions(),
            source_node_desc: arena.node_description(source_node),
            wb,
            classifier_mask: wb.classifier_mask as i32,
            model_precomp,
            nogo_cost,
            reached_endpoint,
            ref_track_penalty,
            target_node_eval,
            sections: section_evals.as_slice(),
        })
    }
}

/// Expands a single incoming `origin` state across a pre-evaluated [`PreparedLink`] during
/// non-detail A\* search (`holder_buf.len() > 1`), avoiding repeated link-invariant work.
#[allow(clippy::too_many_arguments)]
pub(crate) fn advance_prepared_link(
    prepared: &PreparedLink<'_>,
    origin: &PathState,
    arena: &GraphArena,
    model: &PathModel,
    ctx: &SearchContext,
    pre_paths: &[PrePath],
) -> Option<PathState> {
    let wb = prepared.wb;
    let is_traffic_backbone = origin.cost == 0 && wb.is_traffic_backbone > 0.0;
    let last_prio = origin.priority_classifier;

    let mut path = PathState {
        cost: origin.cost,
        airdistance: 0,
        source_node_raw: prepared.source_id.0,
        target_node: prepared.target_id,
        link_raw: prepared.link_id.0,
        tree_depth: origin.tree_depth + 1,
        parent_idx: NO_PARENT,
        origin_lon: origin.origin_lon,
        origin_lat: origin.origin_lat,
        last_classifier: origin.last_classifier,
        last_initial_cost: origin.last_initial_cost,
        priority_classifier: wb.priority_classifier as i32,
        selev: origin.selev,
        bitfield: origin.bitfield,
        snapped_endpoint: false,
        model_state: origin.model_state.clone(),
    };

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
        path.cost += ic as i32;
    }
    path.last_classifier = new_classifier;
    path.last_initial_cost = new_initial_cost;

    // Destination-only access logic (bit 64 in classifier_mask)
    let classifier_mask = prepared.classifier_mask;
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

    let mut lon0 = origin.origin_lon;
    let mut lat0 = origin.origin_lat;
    let mut lon1 = prepared.source_lon;
    let mut lat1 = prepared.source_lat;
    let mut ele1 = origin.selev;

    let crossing_possible = ctx.config.bike_mode
        && ctx.config.consider_crossing
        && last_prio > 0
        && last_prio >= ctx.config.crossing_prio_h
        && path.priority_classifier <= ctx.config.crossing_prio_l
        && prepared.source_node_desc.is_some()
        && (ctx.config.cost_to_left_from_h.iter().any(|&c| c != 0)
            || ctx.config.cost_to_right_from_h.iter().any(|&c| c != 0));
    let need_angle_base = !matches!(model, PathModel::Std) || wb.turn_cost != 0.0;

    let n_sections = prepared.sections.len();
    for (nsection, se) in prepared.sections.iter().enumerate() {
        path.origin_lon = lon1;
        path.origin_lat = lat1;

        let lon2 = se.lon2;
        let lat2 = se.lat2;
        let is_startpoint = lon0 == -1 && lat0 == -1;

        // Turn restriction check on first section
        if nsection == 0
            && ctx.config.consider_turn_restrictions
            && !is_startpoint
            && prepared.source_has_restrictions
        {
            let restrictions = arena.node_restrictions(prepared.source_id);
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

        let mut ele2 = if se.stop_at_endpoint {
            interpolate_ele(ele1, se.origin_ele2, se.way_fraction)
        } else {
            se.origin_ele2
        };

        let dist = se.dist_m;
        let need_angle = need_angle_base || (nsection == 0 && crossing_possible);
        let (angle, cosangle) = if need_angle {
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
            (ang.angle_deg, ang.cos_angle)
        } else {
            (0.0, 1.0)
        };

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

        let mut section_cost = match (&mut path.model_state, model, prepared.model_precomp) {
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
                ModelLinkPrecomp::Std(divs),
            ) => process_std_section::<false>(
                &ctx.config,
                &ctx.profile,
                prepared.source_node_desc,
                wb,
                divs,
                dist,
                delta_h,
                angle,
                cosangle,
                nsection,
                last_prio,
                ehbd,
                ehbu,
                total_time,
                total_energy,
                elevation_buffer,
                uphill_cost_div,
                downhill_cost_div,
                None,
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
                ModelLinkPrecomp::Kinematic(klink),
            ) => {
                let no_cost = matches!(model, PathModel::KinematicNoCost(_));
                process_kinematic_section::<false>(
                    km,
                    klink,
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
                    None,
                )
            }
            _ => return None,
        };

        if section_cost < 0.0 || section_cost + f64::from(path.cost) >= 2_000_000_000.0 {
            return None;
        }
        if is_traffic_backbone {
            section_cost = 0.0;
        }
        path.cost += section_cost as i32;

        if se.stop_at_endpoint {
            if !apply_nogo_cost(&mut path.cost, prepared.nogo_cost) {
                return None;
            }
            path.snapped_endpoint = true;
            path.selev = ele2;
            return Some(path);
        }

        if nsection + 1 == n_sections {
            path.cost += prepared.ref_track_penalty;
            path.selev = ele2;
            break;
        }

        lon0 = lon1;
        lat0 = lat1;
        lon1 = lon2;
        lat1 = lat2;
        ele1 = ele2;
    }

    if !apply_nogo_cost(&mut path.cost, prepared.nogo_cost) {
        return None;
    }

    if !prepared.reached_endpoint
        && let Some(nb) = prepared.target_node_eval
    {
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
        }
        path.cost += nb.initial_cost as i32;
    }

    Some(path)
}

/// Expands `origin` across `link_id`, computing all way, turn, elevation, nogo, and node costs.
/// Returns `None` if the transition is forbidden or exceeds cost limits.
#[allow(clippy::too_many_arguments)]
#[inline]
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
    detail: Option<&mut DetailCollector>,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState> {
    if let Some(d) = detail {
        advance_link_impl::<true>(
            origin,
            link_id,
            arena,
            model,
            ctx,
            way_eval,
            node_eval,
            ref_track,
            pre_paths,
            Some(d),
            transfer_buf,
        )
    } else {
        advance_link_impl::<false>(
            origin,
            link_id,
            arena,
            model,
            ctx,
            way_eval,
            node_eval,
            ref_track,
            pre_paths,
            None,
            transfer_buf,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn advance_link_impl<const RECORD_DETAIL: bool>(
    origin: &PathState,
    link_id: LinkId,
    arena: &GraphArena,
    model: &PathModel,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    ref_track: Option<&OsmTrack>,
    pre_paths: &[PrePath],
    detail: Option<&mut DetailCollector>,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState> {
    let source_id = origin.target_node;
    let link = arena.link(link_id);
    let target_id = link.target(source_id);
    let is_reverse = link.is_reverse(source_id);

    let desc = arena.link_description(link)?;

    let permissive_detour = RECORD_DETAIL && detail.as_deref().is_some_and(|d| d.permissive_detour);

    let wb = way_eval.evaluate_by_id(
        ctx.inverse_direction ^ is_reverse,
        arena.generation(),
        link.desc_id(),
        desc,
    );
    let cost_factor = wb.cost_factor;
    if cost_factor > 9998.0 && !permissive_detour {
        return None;
    }

    let source_node = arena.node(source_id);
    let target_node = arena.node(target_id);
    let collect_track = RECORD_DETAIL && !permissive_detour;
    let mut section_msg = RECORD_DETAIL.then(MessageData::default);
    let mut link_elems: Vec<PathElement> = Vec::new();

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
        priority_classifier: wb.priority_classifier as i32,
        selev: origin.selev,
        bitfield: origin.bitfield,
        snapped_endpoint: false,
        model_state: origin.model_state.clone(),
    };

    let is_traffic_backbone = path.cost == 0 && wb.is_traffic_backbone > 0.0;
    let last_prio = origin.priority_classifier;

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
        if let Some(m) = section_msg.as_mut() {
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

    let model_precomp = ModelLinkPrecomp::from_model(model, wb)?;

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
    let way_desc_str = RECORD_DETAIL.then(|| {
        ctx.profile
            .lookups
            .way
            .key_value_description(ctx.inverse_direction ^ is_reverse, desc)
    });
    let source_node_desc = arena.node_description(source_node);
    let crossing_possible = !RECORD_DETAIL
        && ctx.config.bike_mode
        && ctx.config.consider_crossing
        && last_prio > 0
        && last_prio >= ctx.config.crossing_prio_h
        && path.priority_classifier <= ctx.config.crossing_prio_l
        && source_node_desc.is_some()
        && (ctx.config.cost_to_left_from_h.iter().any(|&c| c != 0)
            || ctx.config.cost_to_right_from_h.iter().any(|&c| c != 0));
    let need_angle_base = RECORD_DETAIL || !matches!(model, PathModel::Std) || wb.turn_cost != 0.0;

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

        // Turn restriction check on first section (relaxed only for off-route voice-hint detours)
        if nsection == 0
            && ctx.config.consider_turn_restrictions
            && !permissive_detour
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

        let mut seg = ctx.calc_distance(lon1, lat1, lon2, lat2, nogo_cost);
        nogo_cost = seg.nogo_cost;

        let mut stop_at_endpoint = false;
        if seg.shortest_match {
            if ctx.is_endpoint {
                stop_at_endpoint = true;
                ele2 = interpolate_ele(ele1, ele2, seg.way_fraction);
            } else {
                // Start snap inside this link: reset cost/state and interpolate start elevation
                // identically across search and detail replay.
                path.cost = 0;
                path.model_state.reset();
                link_dist_total = 0;
                lon0 = -1;
                lat0 = -1;
                is_startpoint = true;
                ele1 = interpolate_ele(ele1, ele2, 1.0 - seg.way_fraction);

                if collect_track {
                    link_elems.clear();
                    section_msg = Some(MessageData::default());
                    if seg.way_fraction > 0.0 {
                        link_elems.push(PathElement::new(seg.shortest_coord, ele1, 0, None));
                    }
                }

                if ctx.check_pending_endpoint() {
                    // Discard the first probe's nogo cost over `(start_cp -> lon2)` so we neither
                    // double-charge soft nogos nor reject on hard nogos lying past `end_cp`.
                    seg = ctx.calc_distance(
                        seg.shortest_coord.ilon,
                        seg.shortest_coord.ilat,
                        lon2,
                        lat2,
                        0.0,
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
        if let Some(m) = section_msg.as_mut() {
            m.linkdist += dist;
        }
        link_dist_total += dist;

        let need_angle = need_angle_base || (nsection == 0 && crossing_possible);
        let (angle, cosangle) = if need_angle {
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
            (ang.angle_deg, ang.cos_angle)
        } else {
            (0.0, 1.0)
        };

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

        let mut section_cost = match (&mut path.model_state, model, model_precomp) {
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
                ModelLinkPrecomp::Std(divs),
            ) => if collect_track {
                process_std_section::<true>(
                    &ctx.config,
                    &ctx.profile,
                    source_node_desc,
                    wb,
                    divs,
                    dist,
                    delta_h,
                    angle,
                    cosangle,
                    nsection,
                    last_prio,
                    ehbd,
                    ehbu,
                    total_time,
                    total_energy,
                    elevation_buffer,
                    uphill_cost_div,
                    downhill_cost_div,
                    section_msg.as_mut(),
                )
            } else {
                process_std_section::<false>(
                    &ctx.config,
                    &ctx.profile,
                    source_node_desc,
                    wb,
                    divs,
                    dist,
                    delta_h,
                    angle,
                    cosangle,
                    nsection,
                    last_prio,
                    ehbd,
                    ehbu,
                    total_time,
                    total_energy,
                    elevation_buffer,
                    uphill_cost_div,
                    downhill_cost_div,
                    section_msg.as_mut(),
                )
            },
            (
                ModelState::Kinematic {
                    ekin,
                    total_time,
                    total_energy,
                    floating_angle_left,
                    floating_angle_right,
                },
                PathModel::Kinematic(km) | PathModel::KinematicNoCost(km),
                ModelLinkPrecomp::Kinematic(klink),
            ) => {
                let no_cost = matches!(model, PathModel::KinematicNoCost(_));
                process_kinematic_section::<RECORD_DETAIL>(
                    km,
                    klink,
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
                    section_msg.as_mut(),
                )
            }
            _ => return None,
        };

        if section_cost < 0.0 || section_cost + f64::from(path.cost) >= 2_000_000_000.0 {
            return None;
        }
        if is_traffic_backbone {
            section_cost = 0.0;
        }
        path.cost += section_cost as i32;

        if let Some(m) = section_msg.as_mut() {
            m.turnangle = angle as f32;
            m.time = path.model_state.total_time() as f32;
            m.energy = path.model_state.total_energy() as f32;
            m.priorityclassifier = path.priority_classifier;
            m.classifiermask = classifier_mask;
            if stop_at_endpoint {
                m.lon = seg.shortest_coord.ilon;
                m.lat = seg.shortest_coord.ilat;
                m.ele = ele2;
            } else {
                m.lon = lon2;
                m.lat = lat2;
                m.ele = origin_ele2;
            }
            m.way_key_values = way_desc_str.clone();
        }

        if permissive_detour {
            if let Some(d) = detail {
                d.first_section_message = section_msg;
            }
            return Some(path);
        }

        if stop_at_endpoint {
            if !apply_nogo_cost(&mut path.cost, nogo_cost) {
                return None;
            }
            path.snapped_endpoint = true;
            path.selev = ele2;
            if let Some(d) = detail {
                link_elems.push(PathElement::new(
                    seg.shortest_coord,
                    ele2,
                    path.cost,
                    section_msg,
                ));
                d.nodes.extend(link_elems);
            }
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

        if collect_track {
            link_elems.push(PathElement::new(
                RawCoord::new(lon2, lat2),
                origin_ele2,
                path.cost,
                section_msg.take(),
            ));
            section_msg = Some(MessageData::default());
        }
        lon0 = lon1;
        lat0 = lat1;
        lon1 = lon2;
        lat1 = lat2;
        ele1 = ele2;
    }

    if !apply_nogo_cost(&mut path.cost, nogo_cost) {
        return None;
    }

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
            if let Some(m) = section_msg.as_mut() {
                m.vnode1 = (f64::from(nb.max_speed) + 0.5) as i32;
            }
        }
        if let Some(m) = section_msg.as_mut() {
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

    if let Some(d) = detail {
        link_elems.push(PathElement::new(
            target_node.coord,
            target_node.selev,
            path.cost,
            section_msg,
        ));
        d.nodes.extend(link_elems);
    }
    Some(path)
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn process_std_section<const DETAIL_MODE: bool>(
    cfg: &crate::config::RoutingConfig,
    profile: &CompiledProfile,
    source_node_desc: Option<&[u8]>,
    wb: WayBuiltins,
    divs: StdElevationDivs,
    dist: i32,
    delta_h: f64,
    angle: f64,
    cosangle: f64,
    nsection: usize,
    old_prio: i32,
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

    *downhill_cost_div = divs.downhill_cost_div;
    let downhill_max_slope_div = divs.downhill_max_slope_div;
    *uphill_cost_div = divs.uphill_cost_div;
    let uphill_max_slope_div = divs.uphill_max_slope_div;

    let mut turncost = if turncostbase == 0.0 {
        0
    } else {
        ((1.0 - cosangle) * f64::from(turncostbase) + 0.2) as i32
    };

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

    let mut apply_hysteresis = |buf: &mut i32, cost_div: i32, max_slope: f32, max_slope_div: i32| -> f32 {
        if *buf > cfg.elevation_penalty_buffer {
            let mut weight = 1.0f32;
            let excess = *buf - cfg.elevation_penalty_buffer;
            let reduce_i64 = i64::from(dist) * i64::from(cfg.elevation_buffer_reduce);
            let excess_i64 = i64::from(excess);
            let mut reduce = if reduce_i64 > excess_i64 {
                weight = excess_i64 as f32 / reduce_i64 as f32;
                excess
            } else {
                reduce_i64.max(0) as i32
            };
            reduce = reduce.max(*buf - cfg.elevation_max_buffer);
            *buf -= reduce;
            let mut ele_cost = 0.0f32;
            if cost_div > 0 {
                ele_cost += (reduce as f32).min(dist as f32 * max_slope) / cost_div as f32;
            }
            if max_slope_div > 0 {
                ele_cost += (0.0f32).max(reduce as f32 - dist as f32 * max_slope)
                    / max_slope_div as f32;
            }
            if ele_cost > 0.0 {
                section_cost += f64::from(ele_cost);
                if let Some(m) = message.as_deref_mut() {
                    m.linkelevationcost += ele_cost as i32;
                }
            }
            weight
        } else {
            if *buf < 0 {
                *buf = 0;
            }
            0.0
        }
    };

    let downweight = apply_hysteresis(
        ehbd,
        *downhill_cost_div,
        downhillmaxslope,
        downhill_max_slope_div,
    );
    let upweight = apply_hysteresis(
        ehbu,
        *uphill_cost_div,
        uphillmaxslope,
        uphill_max_slope_div,
    );

    let eff_cf = cfup * upweight + cf * (1.0 - upweight - downweight) + cfdown * downweight;
    if let Some(m) = message {
        m.costfactor = eff_cf;
    }
    section_cost += f64::from(dist as f32 * eff_cf + 0.5);

    // Kinematic travel time & energy estimation (detail mode only)
    if DETAIL_MODE {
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
#[inline]
fn process_kinematic_section<const RECORD_DETAIL: bool>(
    km: &KinematicParams,
    klink: KinematicLinkParams,
    inverse_direction: bool,
    wb: WayBuiltins,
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
            if RECORD_DETAIL
                && let Some(m) = message.as_deref_mut()
            {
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
    let eff_limit = klink.eff_limit;
    let emax = klink.emax;
    let elow = klink.elow;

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

    if RECORD_DETAIL
        && let Some(m) = message
    {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaking_speed_cache_matches_uncached_bit_for_bit() {
        let vmax = 80.0 / 3.6;
        let f_air = 0.4;
        let p_standby = 250.0;
        let f_roll = 232.0;
        let pw = 2.0 * f_air * vmax * vmax * vmax - p_standby;
        let cost0 = (pw + p_standby) / vmax + f_roll + f_air * vmax * vmax;
        let km = KinematicParams {
            turn_angle_decay_time: 5.0,
            f_roll,
            f_air,
            f_recup: 400.0,
            p_standby,
            outside_temp: 20.0,
            recup_efficiency: 0.7,
            total_weight: 1640.0,
            vmax,
            left_way_speed: 12.0 / 3.6,
            right_way_speed: 12.0 / 3.6,
            pw,
            cost0,
            breaking_speed_cache: BreakingSpeedCache::default(),
        };

        let speed = 10.0;
        let original = km.breaking_speed(speed);
        let mut changed = km.clone();
        changed.f_roll *= 2.0;
        let expected = changed.compute_breaking_speed(speed);
        assert_ne!(original.to_bits(), expected.to_bits());
        assert_eq!(changed.breaking_speed(speed).to_bits(), expected.to_bits());
        assert_eq!(km.breaking_speed(speed).to_bits(), original.to_bits());

        // 24 distinct speeds (> 16 slots to force evictions) plus repeated lookups & edge values
        let mut speeds: Vec<f64> = (1..=24).map(|k| f64::from(k * 5) / 3.6).collect();
        speeds.extend_from_slice(&[0.1, 1.0, -0.0, f64::NAN]);

        for _round in 0..3 {
            for &vl in &speeds {
                let cached = km.breaking_speed(vl);
                let direct = km.compute_breaking_speed(vl);
                assert_eq!(
                    cached.to_bits(),
                    direct.to_bits(),
                    "breaking_speed mismatch for vl={vl}"
                );
            }
        }
    }

    #[test]
    fn definitely_worse_than_saturates_without_overflow() {
        let mut a = PathState::seed(NodeId(1), 0, &PathModel::Std);
        let mut b = PathState::seed(NodeId(1), 0, &PathModel::Std);
        a.cost = i32::MAX;
        b.cost = i32::MAX - 10;
        if let ModelState::Std {
            ehbu,
            uphill_cost_div,
            ..
        } = &mut b.model_state
        {
            *ehbu = 1_000_000;
            *uphill_cost_div = 1;
        }
        assert!(!a.definitely_worse_than(&b));

        let mut ka = PathState::seed(NodeId(1), 0, &PathModel::Kinematic(KinematicParams {
            turn_angle_decay_time: 5.0,
            f_roll: 232.0,
            f_air: 0.4,
            f_recup: 400.0,
            p_standby: 250.0,
            outside_temp: 20.0,
            recup_efficiency: 0.7,
            total_weight: 1640.0,
            vmax: 20.0,
            left_way_speed: 3.0,
            right_way_speed: 3.0,
            pw: 6150.0,
            cost0: 712.0,
            breaking_speed_cache: BreakingSpeedCache::default(),
        }));
        let mut kb = ka.clone();
        ka.cost = i32::MAX;
        kb.cost = i32::MAX - 50;
        assert!(!ka.definitely_worse_than(&kb));
    }

    #[test]
    fn advance_prepared_link_matches_advance_link_bit_for_bit() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use brouter_codec::MicroCacheBuilder;
        use brouter_expressions::LookupMetadata;
        use brouter_mapaccess::{
            MemorySegmentSource, NodesCache, SegmentSource, rd5_diff::write_rd5_container,
        };

        use crate::config::{RoutingConfig, RoutingRequest};
        use crate::nogo::NogoArea;

        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").expect("lookups"),
        );
        let mut ld_res = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
        lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_res);
        lookups.way.add_tag_to_data("maxspeed", "50", &mut ld_res);
        let res_tags = lookups.way.encode(&ld_res).unwrap();

        let divisor = 32;
        let cell = 1_000_000 / divisor;
        let lon_deg = 188;
        let lat_deg = 140;
        let lon_idx = lon_deg * divisor + 5;
        let lat_idx = lat_deg * divisor + 5;
        let base_lon = lon_idx * cell;
        let base_lat = lat_idx * cell;

        let c0 = RawCoord::new(base_lon + 1000, base_lat + 1000);
        let c1 = RawCoord::new(base_lon + 3000, base_lat + 1000);
        let mid = RawCoord::new(base_lon + 2000, base_lat + 1120);

        let mut gw = brouter_util::ByteWriter::new();
        gw.write_var_i32(mid.ilon - c0.ilon);
        gw.write_var_i32(mid.ilat - c0.ilat);
        gw.write_var_i32(12);
        let geom = gw.into_vec();

        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        let coords = [c0, c1];
        let elevs = [i16::MIN, 460i16];
        let mut order: Vec<(u32, usize)> = coords
            .iter()
            .enumerate()
            .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
            .collect();
        order.sort_by_key(|&(id, _)| id);

        for &(_, idx) in &order {
            let c = coords[idx];
            {
                let w = builder.writer_mut();
                w.write_bool(false);
                w.write_i16(elevs[idx]);
                w.write_var_bytes(None);
                let other = 1 - idx;
                let tc = coords[other];
                let ph = w.write_size_placeholder();
                w.write_var_i32(tc.ilon - c.ilon);
                w.write_var_i32(tc.ilat - c.ilat);
                w.write_mode_and_desc(idx == 1, Some(&res_tags));
                if idx == 0 {
                    w.write_bytes(&geom);
                }
                w.inject_size(ph);
            }
            builder.finish_node(c.pack_id());
        }

        let encoded = builder.finish().encode().unwrap();
        let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
        let sub_idx = 5 * 32 + 5;
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let mut subs = vec![None; 1024];
        subs[sub_idx] = Some(encoded);
        tiles[tile_idx] = Some(subs);
        let rd5_bytes = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);
        let mut mem = MemorySegmentSource::new();
        mem.insert("E5_N50.rd5", rd5_bytes);
        let src: Arc<dyn SegmentSource> = Arc::new(mem);

        let mut ref_track = OsmTrack::new("ref");
        ref_track.nodes.push(PathElement::new(c0, 400, 0, None));
        ref_track.nodes.push(PathElement::new(c1, 460, 100, None));
        ref_track.build_indices();

        for profile_path in [
            "../../fixtures/profiles2/trekking.brf",
            "../../fixtures/profiles2/car-vario.brf",
        ] {
            let profile = Arc::new(
                CompiledProfile::from_file(profile_path, Arc::clone(&lookups), &HashMap::new())
                    .unwrap(),
            );
            let model = PathModel::from_profile(&profile);
            let mut way_eval = WayEvaluator::new(Arc::clone(&profile));
            let mut node_eval = NodeEvaluator::new(Arc::clone(&profile));
            let mut cache = NodesCache::new(Arc::clone(&src), lookups.lookup_version, false);
            let n0 = cache.get_start_node(c0, &mut way_eval).unwrap().unwrap();
            cache.expand_hollow_targets(n0, &mut way_eval).unwrap();
            let lid = cache.arena.links_of(n0).next().unwrap().0;

            let req = RoutingRequest::new(vec![]);
            let cfg = RoutingConfig::from_profile(&profile, &req);
            let soft_nogo = NogoArea::circle("soft", mid, 40.0, Some(5.0));
            let hard_nogo = NogoArea::circle("hard", mid, 40.0, None);

            // Two holders with distinct incoming angles, costs, and propagated bridge elevations
            let mut h1 = PathState::seed(n0, 420, &model);
            h1.cost = 150;
            h1.origin_lon = c0.ilon - 500;
            h1.origin_lat = c0.ilat;
            h1.priority_classifier = 10;

            let mut h2 = PathState::seed(n0, 444, &model);
            h2.cost = 210;
            h2.origin_lon = c0.ilon;
            h2.origin_lat = c0.ilat - 500;
            h2.priority_classifier = 25;

            let pre_paths = [PrePath {
                angle: 90.0,
                priority_classifier: 28,
                classifier_mask: 8,
            }];

            for (nogos, use_ref, end_target) in [
                (vec![], false, None),
                (vec![soft_nogo.clone()], true, None),
                (vec![hard_nogo.clone()], false, None),
                (
                    vec![soft_nogo],
                    false,
                    Some(SegmentTarget {
                        coord: mid,
                        radius: 1.5,
                    }),
                ),
            ] {
                let mut ctx = SearchContext::new(Arc::clone(&profile), cfg.clone(), nogos, None);
                let mut tbuf_a = Vec::new();
                let mut tbuf_b = Vec::new();
                let mut sec_evals = Vec::new();
                let rt = use_ref.then_some(&ref_track);

                let prepared = PreparedLink::prepare(
                    n0,
                    lid,
                    &cache.arena,
                    &model,
                    &mut ctx,
                    &mut way_eval,
                    &mut node_eval,
                    rt,
                    end_target.clone(),
                    &mut tbuf_b,
                    &mut sec_evals,
                );

                for holder in [&h1, &h2] {
                    if let Some(t) = end_target.clone() {
                        ctx.set_waypoint(t, None, true);
                    }
                    let direct = advance_link(
                        holder,
                        lid,
                        &cache.arena,
                        &model,
                        &mut ctx,
                        &mut way_eval,
                        &mut node_eval,
                        rt,
                        &pre_paths,
                        None,
                        &mut tbuf_a,
                    );
                    if end_target.is_some() {
                        ctx.unset_waypoint();
                    }
                    let direct = direct.filter(|c| end_target.is_none() || c.snapped_endpoint);

                    let via_prep = prepared.as_ref().and_then(|p| {
                        advance_prepared_link(p, holder, &cache.arena, &model, &ctx, &pre_paths)
                    });

                    assert_eq!(direct.is_some(), via_prep.is_some());
                    if let (Some(a), Some(b)) = (direct, via_prep) {
                        assert_eq!(a.cost, b.cost);
                        assert_eq!(a.selev, b.selev);
                        assert_eq!(a.origin_lon, b.origin_lon);
                        assert_eq!(a.origin_lat, b.origin_lat);
                        assert_eq!(a.bitfield, b.bitfield);
                        assert_eq!(a.snapped_endpoint, b.snapped_endpoint);
                        assert_eq!(a.last_classifier.to_bits(), b.last_classifier.to_bits());
                        assert_eq!(a.last_initial_cost.to_bits(), b.last_initial_cost.to_bits());
                        assert_eq!(a.priority_classifier, b.priority_classifier);
                        assert_eq!(format!("{:?}", a.model_state), format!("{:?}", b.model_state));
                    }
                }
            }
        }
    }
}

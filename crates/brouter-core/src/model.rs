//! Path cost models (`StdModel`, `KinematicModel`, `KinematicNoCostModel`) and
//! `advance_link` matching `OsmPath`, `StdPath`, and `KinematicPath`.

use std::cell::Cell;
use std::sync::Arc;

use brouter_expressions::{
    CompiledProfile, ElevationDivs, NodeBuiltins, NodeEvaluator, WayBuiltins, WayEvaluator,
};
use brouter_mapaccess::{GraphArena, LinkId, NodeId, TransferNode, decode_geometry, is_turn_forbidden};
use brouter_util::{RawCoord, calc_angle, calc_cos_angle, lon_lat_to_meter_scales};

use crate::config::{SearchContext, SegmentTarget};
use crate::track::{MessageData, OsmTrack, PathElement};

const GRAVITY: f64 = 9.81;
const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

const PATH_START_BIT: u8 = 1 << 0;
const CAN_LEAVE_DESTINATION_BIT: u8 = 1 << 1;
const IS_ON_DESTINATION_BIT: u8 = 1 << 2;
const HAD_DESTINATION_START_BIT: u8 = 1 << 3;
const SNAPPED_ENDPOINT_BIT: u8 = 1 << 4;
const DEPTH_SHIFT: u8 = 5;
const DEPTH_MASK: u8 = 0b11 << DEPTH_SHIFT;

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

    /// Seconds and joules for `dist` meters without turns, slopes, or speed limits.
    ///
    /// Used for straight legs, which follow no road that could tell the speed. (Upstream takes
    /// the lowest speed anywhere on the route instead, so one flight of stairs decides it.)
    pub fn time_and_energy_on_flat_ground(&self, cfg: &crate::config::RoutingConfig, dist: f64) -> (f32, f32) {
        let (speed, power_loss, force) = match self {
            Self::Std => {
                let f_roll = cfg.total_mass * GRAVITY * cfg.default_c_r;
                let speed = std_speed(cfg, 0.0, f_roll, cfg.max_speed);
                (speed, 0.0, cfg.s_c_x * speed * speed + f_roll)
            }
            Self::Kinematic(km) | Self::KinematicNoCost(km) => {
                let force = km.f_air * km.vmax * km.vmax + km.f_roll;
                // Half of the standby power, as in `process_kinematic_section`.
                (km.vmax, 0.5 * km.p_standby, force)
            }
        };
        if speed > 0.0 {
            let time = dist / speed;
            (time as f32, (dist * force + time * power_loss) as f32)
        } else {
            (0.0, 0.0)
        }
    }
}

/// Travel speed in m/s of `StdModel` on a slope, `f_roll` being the force to overcome there.
fn std_speed(cfg: &crate::config::RoutingConfig, incline: f64, f_roll: f64, max_speed: f64) -> f64 {
    if cfg.foot_mode {
        cfg.max_speed * (-3.5 * (incline + 0.05).abs()).exp()
    } else if cfg.bike_mode {
        solve_cubic(cfg.s_c_x, f_roll, cfg.biker_power).min(max_speed)
    } else {
        max_speed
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

/// Compact model-specific mutable state carried in `open_slab` during A\* search.
pub trait SearchModelState: Copy + Default + std::fmt::Debug {
    fn reset(&mut self);
    fn elevation_correction(&self) -> i32;
    fn definitely_worse_than(&self, self_cost: i32, other: &Self, other_cost: i32) -> bool;
}

/// Compact search-only state for `StdModel` (16 bytes, align 4).
/// Detail-only fields (`total_time`, `total_energy`, `elevation_buffer`) live in [`DetailAccum`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StdModelState {
    pub ehbd: i32,
    pub ehbu: i32,
    pub uphill_cost_div: i32,
    pub downhill_cost_div: i32,
}

impl SearchModelState for StdModelState {
    #[inline]
    fn reset(&mut self) {
        *self = Self::default();
    }

    #[inline]
    fn elevation_correction(&self) -> i32 {
        (if self.downhill_cost_div > 0 {
            self.ehbd / self.downhill_cost_div
        } else {
            0
        }) + (if self.uphill_cost_div > 0 {
            self.ehbu / self.uphill_cost_div
        } else {
            0
        })
    }

    #[inline]
    fn definitely_worse_than(&self, self_cost: i32, other: &Self, other_cost: i32) -> bool {
        let mut c = other_cost;
        if other.downhill_cost_div > 0 {
            let delta = other.ehbd / other.downhill_cost_div
                - if self.downhill_cost_div > 0 {
                    self.ehbd / self.downhill_cost_div
                } else {
                    0
                };
            if delta > 0 {
                c = c.saturating_add(delta);
            }
        }
        if other.uphill_cost_div > 0 {
            let delta = other.ehbu / other.uphill_cost_div
                - if self.uphill_cost_div > 0 {
                    self.ehbu / self.uphill_cost_div
                } else {
                    0
                };
            if delta > 0 {
                c = c.saturating_add(delta);
            }
        }
        self_cost > c
    }
}

/// Compact search-only state for `KinematicModel` / `KinematicNoCostModel` (16 bytes, align 8).
/// Detail-only fields (`total_time`, `total_energy`) live in [`DetailAccum`].
#[derive(Debug, Clone, Copy, Default)]
pub struct KinematicModelState {
    pub ekin: f64,
    pub floating_angle_left: f32,
    pub floating_angle_right: f32,
}

impl SearchModelState for KinematicModelState {
    #[inline]
    fn reset(&mut self) {
        *self = Self::default();
    }

    #[inline]
    fn elevation_correction(&self) -> i32 {
        0
    }

    #[inline]
    fn definitely_worse_than(&self, self_cost: i32, _other: &Self, other_cost: i32) -> bool {
        self_cost > other_cost.saturating_add(100)
    }
}

/// Replay-only cumulative travel time, energy, and elevation smoothing buffer, kept out of
/// hot A\* search states.
#[derive(Debug, Clone, Copy)]
pub enum DetailAccum {
    Std {
        total_time: f32,
        total_energy: f32,
        elevation_buffer: f32,
    },
    Kinematic {
        total_time: f64,
        total_energy: f64,
    },
}

impl DetailAccum {
    #[inline]
    pub const fn new_std() -> Self {
        Self::Std {
            total_time: 0.0,
            total_energy: 0.0,
            elevation_buffer: 0.0,
        }
    }

    #[inline]
    pub const fn new_kinematic() -> Self {
        Self::Kinematic {
            total_time: 0.0,
            total_energy: 0.0,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        *self = match self {
            Self::Std { .. } => Self::new_std(),
            Self::Kinematic { .. } => Self::new_kinematic(),
        };
    }

    #[inline]
    pub fn total_time(&self) -> f64 {
        match *self {
            Self::Std { total_time, .. } => f64::from(total_time),
            Self::Kinematic { total_time, .. } => total_time,
        }
    }

    #[inline]
    pub fn total_energy(&self) -> f64 {
        match *self {
            Self::Std { total_energy, .. } => f64::from(total_energy),
            Self::Kinematic { total_energy, .. } => total_energy,
        }
    }
}

/// Static-dispatch cost model trait binding each model to its compact [`SearchModelState`].
pub trait SearchModel {
    type State: SearchModelState;

    fn is_kinematic(&self) -> bool;

    fn new_detail_accum(&self) -> DetailAccum;

    fn link_precomp(&self, wb: WayBuiltins) -> Option<ModelLinkPrecomp>;

    /// Whether turn instructions also mention ways that this vehicle must not use.
    fn mentions_forbidden_ways(&self) -> bool {
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn process_section(
        &self,
        state: &mut Self::State,
        detail_accum: Option<&mut DetailAccum>,
        cfg: &crate::config::RoutingConfig,
        profile: &CompiledProfile,
        inverse_direction: bool,
        source_node_desc: Option<&[u8]>,
        wb: WayBuiltins,
        model_precomp: ModelLinkPrecomp,
        dist: i32,
        delta_h: f64,
        elevation: f64,
        angle: f64,
        cosangle: f64,
        is_startpoint: bool,
        nsection: usize,
        old_prio: i32,
        prio: i32,
        classifier_mask: i32,
        pre_paths: &[PrePath],
        collect_track: bool,
        message: Option<&mut MessageData>,
    ) -> f64;

    fn apply_target_node(
        &self,
        state: &mut Self::State,
        node_max_speed: f32,
        message: Option<&mut MessageData>,
    );
}

/// Zero-sized monomorphized standard cost model (`StdModel`).
#[derive(Debug, Clone, Copy, Default)]
pub struct StdSearchModel;

impl SearchModel for StdSearchModel {
    type State = StdModelState;

    #[inline]
    fn is_kinematic(&self) -> bool {
        false
    }

    #[inline]
    fn new_detail_accum(&self) -> DetailAccum {
        DetailAccum::new_std()
    }

    #[inline]
    fn link_precomp(&self, wb: WayBuiltins) -> Option<ModelLinkPrecomp> {
        Some(ModelLinkPrecomp::Std(wb.elevation_divs))
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn process_section(
        &self,
        state: &mut Self::State,
        detail_accum: Option<&mut DetailAccum>,
        cfg: &crate::config::RoutingConfig,
        profile: &CompiledProfile,
        _inverse_direction: bool,
        source_node_desc: Option<&[u8]>,
        wb: WayBuiltins,
        model_precomp: ModelLinkPrecomp,
        dist: i32,
        delta_h: f64,
        _elevation: f64,
        angle: f64,
        cosangle: f64,
        _is_startpoint: bool,
        nsection: usize,
        old_prio: i32,
        _prio: i32,
        _classifier_mask: i32,
        _pre_paths: &[PrePath],
        collect_track: bool,
        message: Option<&mut MessageData>,
    ) -> f64 {
        let ModelLinkPrecomp::Std(divs) = model_precomp else {
            return -1.0;
        };
        if collect_track {
            process_std_section::<true>(
                cfg,
                profile,
                source_node_desc,
                wb,
                divs,
                dist,
                delta_h,
                angle,
                cosangle,
                nsection,
                old_prio,
                state,
                detail_accum,
                message,
            )
        } else {
            process_std_section::<false>(
                cfg,
                profile,
                source_node_desc,
                wb,
                divs,
                dist,
                delta_h,
                angle,
                cosangle,
                nsection,
                old_prio,
                state,
                detail_accum,
                message,
            )
        }
    }

    #[inline]
    fn apply_target_node(
        &self,
        _state: &mut Self::State,
        _node_max_speed: f32,
        _message: Option<&mut MessageData>,
    ) {
    }
}

/// Monomorphized kinematic cost model (`KinematicModel` / `KinematicNoCostModel`).
#[derive(Debug, Clone, Copy)]
pub struct KinematicSearchModel<'a> {
    pub params: &'a KinematicParams,
    pub no_cost: bool,
}

impl SearchModel for KinematicSearchModel<'_> {
    type State = KinematicModelState;

    #[inline]
    fn is_kinematic(&self) -> bool {
        true
    }

    #[inline]
    fn new_detail_accum(&self) -> DetailAccum {
        DetailAccum::new_kinematic()
    }

    #[inline]
    fn link_precomp(&self, wb: WayBuiltins) -> Option<ModelLinkPrecomp> {
        KinematicLinkParams::from_way(self.params, wb).map(ModelLinkPrecomp::Kinematic)
    }

    fn mentions_forbidden_ways(&self) -> bool {
        !self.no_cost
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn process_section(
        &self,
        state: &mut Self::State,
        detail_accum: Option<&mut DetailAccum>,
        _cfg: &crate::config::RoutingConfig,
        _profile: &CompiledProfile,
        inverse_direction: bool,
        _source_node_desc: Option<&[u8]>,
        wb: WayBuiltins,
        model_precomp: ModelLinkPrecomp,
        dist: i32,
        delta_h: f64,
        elevation: f64,
        angle: f64,
        cosangle: f64,
        is_startpoint: bool,
        nsection: usize,
        old_prio: i32,
        prio: i32,
        classifier_mask: i32,
        pre_paths: &[PrePath],
        _collect_track: bool,
        message: Option<&mut MessageData>,
    ) -> f64 {
        let ModelLinkPrecomp::Kinematic(klink) = model_precomp else {
            return -1.0;
        };
        if message.is_some() {
            process_kinematic_section::<true>(
                self.params,
                klink,
                inverse_direction,
                wb,
                f64::from(dist),
                delta_h,
                elevation,
                angle,
                cosangle,
                is_startpoint,
                nsection,
                old_prio,
                prio,
                classifier_mask,
                pre_paths,
                self.no_cost,
                state,
                detail_accum,
                message,
            )
        } else {
            process_kinematic_section::<false>(
                self.params,
                klink,
                inverse_direction,
                wb,
                f64::from(dist),
                delta_h,
                elevation,
                angle,
                cosangle,
                is_startpoint,
                nsection,
                old_prio,
                prio,
                classifier_mask,
                pre_paths,
                self.no_cost,
                state,
                detail_accum,
                message,
            )
        }
    }

    #[inline]
    fn apply_target_node(
        &self,
        state: &mut Self::State,
        node_max_speed: f32,
        message: Option<&mut MessageData>,
    ) {
        let node_speed_ms = f64::from(node_max_speed.max(0.0)) / 3.6;
        let e_cap = 0.5 * self.params.total_weight * node_speed_ms * node_speed_ms;
        if state.ekin > e_cap {
            state.ekin = e_cap;
        }
        if let Some(m) = message {
            m.vnode1 = (f64::from(node_max_speed) + 0.5) as i32;
        }
    }
}

/// Sentinel value for `PathState::parent_idx` indicating a root start path.
pub const NO_PARENT: u32 = u32::MAX;
/// Sentinel for absent `LinkId` in compact `PathState` slots.
pub const NO_LINK: u32 = u32::MAX;
/// Sentinel for the end of a directed link's holder chain.
pub const NO_HOLDER: u32 = u32::MAX;

/// Flat track-element and detour-message collector passed to [`advance_link`] during
/// deterministic linear detail replay (eliminates `Arc<ChainNode>` and recursive drops).
#[derive(Debug)]
pub struct DetailCollector {
    /// Track elements accumulated in forward travel order across the replayed leg.
    pub nodes: Vec<PathElement>,
    /// When true, relaxes turn-restriction and `cost_factor > 9998` checks to capture off-route
    /// voice-hint detour branches. Their nodes are of no use.
    pub permissive_detour: bool,
    /// First-section message captured for voice-hint detour branches.
    pub first_section_message: Option<MessageData>,
    /// Replay-only cumulative time/energy/elevation-buffer state.
    pub accum: DetailAccum,
}

impl DetailCollector {
    #[inline]
    pub fn new(accum: DetailAccum) -> Self {
        Self {
            nodes: Vec::new(),
            permissive_detour: false,
            first_section_message: None,
            accum,
        }
    }

    /// Creates a permissive detour probe inheriting the current replay accumulator without
    /// mutating the main replay's state.
    #[inline]
    pub fn detour_from(&self) -> Self {
        Self {
            nodes: Vec::new(),
            permissive_detour: true,
            first_section_message: None,
            accum: self.accum,
        }
    }
}

/// Compact search state at the end of a directed link in the A\* open set.
///
/// Monomorphized over `M`: [`StdSearchState`] is **60 bytes (align 4)** and
/// [`KinematicSearchState`] is **64 bytes (align 8)**, down from 96 bytes.
/// `source_node` is recovered on pop via `arena.link(link).target(target_node)`,
/// while `snapped_endpoint` (bit 4) and saturated `tree_depth` (`0`, `1`, `>=2` in bits 5..=6)
/// are packed into `bitfield`.
#[derive(Debug, Clone, Copy)]
pub struct PathState<M: SearchModelState> {
    pub cost: i32,
    pub airdistance: i32,
    pub target_node: NodeId,
    link_raw: u32,
    /// Parent index in `run_astar`'s compact `SearchTrace` arena (`NO_PARENT` for start paths).
    pub parent_idx: u32,
    pub origin_lon: i32,
    pub origin_lat: i32,
    pub last_classifier: f32,
    pub last_initial_cost: f32,
    pub priority_classifier: i32,
    pub selev: i16,
    /// Packed flags: bits 0..=3 path/destination flags, bit 4 `snapped_endpoint`,
    /// bits 5..=6 saturated `tree_depth` (`0`, `1`, or `2` representing `>= 2`).
    pub bitfield: u8,
    pub model_state: M,
}

/// Compact search state for `StdModel` (60 bytes, align 4).
pub type StdSearchState = PathState<StdModelState>;
/// Compact search state for `KinematicModel` / `KinematicNoCostModel` (64 bytes, align 8).
pub type KinematicSearchState = PathState<KinematicModelState>;

const _: () = {
    assert!(std::mem::size_of::<StdModelState>() == 16);
    assert!(std::mem::align_of::<StdModelState>() == 4);
    assert!(std::mem::size_of::<StdSearchState>() == 60);
    assert!(std::mem::align_of::<StdSearchState>() == 4);
    assert!(std::mem::size_of::<KinematicModelState>() == 16);
    assert!(std::mem::size_of::<KinematicSearchState>() <= 64);
};

impl<M: SearchModelState> PathState<M> {
    #[inline]
    pub fn seed(target_node: NodeId, selev: i16) -> Self {
        Self {
            cost: 0,
            airdistance: 0,
            target_node,
            link_raw: NO_LINK,
            parent_idx: NO_PARENT,
            origin_lon: -1,
            origin_lat: -1,
            last_classifier: 0.0,
            last_initial_cost: 0.0,
            priority_classifier: 0,
            selev,
            bitfield: PATH_START_BIT,
            model_state: M::default(),
        }
    }

    #[inline]
    pub fn link_id(&self) -> Option<LinkId> {
        (self.link_raw != NO_LINK).then_some(LinkId(self.link_raw))
    }

    #[inline]
    pub fn tree_depth(&self) -> u8 {
        (self.bitfield & DEPTH_MASK) >> DEPTH_SHIFT
    }

    #[inline]
    pub fn set_tree_depth(&mut self, depth: u8) {
        let clamped = depth.min(2);
        self.bitfield = (self.bitfield & !DEPTH_MASK) | (clamped << DEPTH_SHIFT);
    }

    #[inline]
    pub fn snapped_endpoint(&self) -> bool {
        self.get_bit(SNAPPED_ENDPOINT_BIT)
    }

    #[inline]
    pub fn set_snapped_endpoint(&mut self, val: bool) {
        self.set_bit(SNAPPED_ENDPOINT_BIT, val);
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
    #[inline]
    pub fn definitely_worse_than(&self, other: &Self) -> bool {
        self.model_state
            .definitely_worse_than(self.cost, &other.model_state, other.cost)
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

/// Precomputed link-invariant speed/energy thresholds for `KinematicModel`.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct KinematicLinkParams {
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

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub enum ModelLinkPrecomp {
    Std(ElevationDivs),
    Kinematic(KinematicLinkParams),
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
    pub(crate) fn prepare<M: SearchModel>(
        source_id: NodeId,
        link_id: LinkId,
        arena: &'a GraphArena,
        model: &M,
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
        let direction = ctx.inverse_direction ^ is_reverse;
        let desc_id = link.desc_id();
        let wb = match way_eval.try_evaluate_by_id_cached(direction, arena.generation(), desc_id) {
            Some(wb) => wb,
            None => {
                let desc = arena.link_description(link)?;
                way_eval.evaluate_by_id(direction, arena.generation(), desc_id, desc)
            }
        };
        if wb.cost_factor > 9998.0 {
            return None;
        }
        let model_precomp = model.link_precomp(wb)?;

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

        let target_node_eval = if !reached_endpoint {
            let node_access_granted = !model.is_kinematic() && wb.node_access_granted != 0.0;
            let node_desc_id = target_node.desc_id();
            let arena_gen = arena.generation();
            let cached = node_eval.try_evaluate_by_id_cached(
                node_access_granted,
                arena_gen,
                node_desc_id,
                Some(way_eval.current_outputs()),
            );
            match cached {
                Some(nb) => {
                    if nb.initial_cost >= 1_000_000.0 {
                        return None;
                    }
                    Some(nb)
                }
                None => {
                    if let Some(node_desc) = arena.node_description(target_node) {
                        let nb = node_eval.evaluate_by_id(
                            node_access_granted,
                            arena_gen,
                            node_desc_id,
                            node_desc,
                            Some(way_eval.current_outputs()),
                        );
                        if nb.initial_cost >= 1_000_000.0 {
                            return None;
                        }
                        Some(nb)
                    } else {
                        None
                    }
                }
            }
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
pub(crate) fn advance_prepared_link<M: SearchModel>(
    prepared: &PreparedLink<'_>,
    origin: &PathState<M::State>,
    arena: &GraphArena,
    model: &M,
    ctx: &SearchContext,
    pre_paths: &[PrePath],
) -> Option<PathState<M::State>> {
    let wb = prepared.wb;
    let is_traffic_backbone = origin.cost == 0 && wb.is_traffic_backbone > 0.0;
    let last_prio = origin.priority_classifier;

    let next_depth = (origin.tree_depth() + 1).min(2);
    let init_bitfield =
        (origin.bitfield & !(SNAPPED_ENDPOINT_BIT | DEPTH_MASK)) | (next_depth << DEPTH_SHIFT);

    let mut path = PathState {
        cost: origin.cost,
        airdistance: 0,
        target_node: prepared.target_id,
        link_raw: prepared.link_id.0,
        parent_idx: NO_PARENT,
        origin_lon: origin.origin_lon,
        origin_lat: origin.origin_lat,
        last_classifier: origin.last_classifier,
        last_initial_cost: origin.last_initial_cost,
        priority_classifier: wb.priority_classifier as i32,
        selev: origin.selev,
        bitfield: init_bitfield,
        model_state: origin.model_state,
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
    let needs_degrees = model.is_kinematic();
    let need_angle_base = needs_degrees || wb.turn_cost != 0.0;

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
            if needs_degrees || (nsection == 0 && crossing_possible) {
                let ang = calc_angle(lon0, lat0, lon1, lat1, lon2, lat2);
                (ang.angle_deg, ang.cos_angle)
            } else {
                (0.0, calc_cos_angle(lon0, lat0, lon1, lat1, lon2, lat2))
            }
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

        let mut section_cost = model.process_section(
            &mut path.model_state,
            None,
            &ctx.config,
            &ctx.profile,
            ctx.inverse_direction,
            if nsection == 0 && ctx.config.bike_mode && ctx.config.consider_crossing {
                prepared.source_node_desc
            } else {
                None
            },
            wb,
            prepared.model_precomp,
            dist,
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
            false,
            None,
        );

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
            path.set_snapped_endpoint(true);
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
        model.apply_target_node(&mut path.model_state, nb.max_speed, None);
        path.cost += nb.initial_cost as i32;
    }

    Some(path)
}

/// Expands `origin` across `link_id`, computing all way, turn, elevation, nogo, and node costs.
/// Returns `None` if the transition is forbidden or exceeds cost limits.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn advance_link<M: SearchModel>(
    origin: &PathState<M::State>,
    link_id: LinkId,
    arena: &GraphArena,
    model: &M,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    ref_track: Option<&OsmTrack>,
    pre_paths: &[PrePath],
    detail: Option<&mut DetailCollector>,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState<M::State>> {
    if detail.is_some() {
        advance_link_impl::<M, true>(
            origin,
            link_id,
            arena,
            model,
            ctx,
            way_eval,
            node_eval,
            ref_track,
            pre_paths,
            detail,
            transfer_buf,
        )
    } else {
        advance_link_impl::<M, false>(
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
fn advance_link_impl<M: SearchModel, const RECORD_DETAIL: bool>(
    origin: &PathState<M::State>,
    link_id: LinkId,
    arena: &GraphArena,
    model: &M,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    ref_track: Option<&OsmTrack>,
    pre_paths: &[PrePath],
    mut detail: Option<&mut DetailCollector>,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState<M::State>> {
    let source_id = origin.target_node;
    let link = arena.link(link_id);
    let target_id = link.target(source_id);
    let is_reverse = link.is_reverse(source_id);

    let permissive_detour = RECORD_DETAIL && detail.as_deref().is_some_and(|d| d.permissive_detour);

    let direction = ctx.inverse_direction ^ is_reverse;
    let desc_id = link.desc_id();
    let detail_desc = if RECORD_DETAIL {
        Some(arena.link_description(link)?)
    } else {
        None
    };
    let wb = if let Some(desc) = detail_desc {
        way_eval.evaluate_by_id(direction, arena.generation(), desc_id, desc)
    } else {
        match way_eval.try_evaluate_by_id_cached(direction, arena.generation(), desc_id) {
            Some(wb) => wb,
            None => {
                let desc = arena.link_description(link)?;
                way_eval.evaluate_by_id(direction, arena.generation(), desc_id, desc)
            }
        }
    };
    let cost_factor = wb.cost_factor;
    if cost_factor > 9998.0 && !permissive_detour {
        return None;
    }

    let source_node = arena.node(source_id);
    let target_node = arena.node(target_id);
    let collect_track = RECORD_DETAIL && !permissive_detour;
    let mut accum = detail.as_deref().map(|d| d.accum);
    let mut section_msg = RECORD_DETAIL.then(MessageData::default);
    let mut link_elems: Vec<PathElement> = Vec::new();

    let next_depth = (origin.tree_depth() + 1).min(2);
    let init_bitfield =
        (origin.bitfield & !(SNAPPED_ENDPOINT_BIT | DEPTH_MASK)) | (next_depth << DEPTH_SHIFT);

    let mut path = PathState {
        cost: origin.cost,
        airdistance: 0,
        target_node: target_id,
        link_raw: link_id.0,
        parent_idx: NO_PARENT,
        origin_lon: origin.origin_lon,
        origin_lat: origin.origin_lat,
        last_classifier: origin.last_classifier,
        last_initial_cost: origin.last_initial_cost,
        priority_classifier: wb.priority_classifier as i32,
        selev: origin.selev,
        bitfield: init_bitfield,
        model_state: origin.model_state,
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

    let model_precomp = model.link_precomp(wb);
    if model_precomp.is_none() && !(permissive_detour && model.mentions_forbidden_ways()) {
        return None;
    }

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
    let way_desc_str: Option<Arc<str>> = RECORD_DETAIL.then(|| {
        Arc::from(
            ctx.profile
                .lookups
                .way
                .key_value_description(direction, detail_desc.unwrap_or(&[])),
        )
    });
    let need_source_desc = RECORD_DETAIL
        || (ctx.config.bike_mode && ctx.config.consider_crossing && last_prio > 0);
    let source_node_desc = need_source_desc.then(|| arena.node_description(source_node)).flatten();
    let crossing_possible = !RECORD_DETAIL
        && ctx.config.bike_mode
        && ctx.config.consider_crossing
        && last_prio > 0
        && last_prio >= ctx.config.crossing_prio_h
        && path.priority_classifier <= ctx.config.crossing_prio_l
        && source_node.has_description()
        && (ctx.config.cost_to_left_from_h.iter().any(|&c| c != 0)
            || ctx.config.cost_to_right_from_h.iter().any(|&c| c != 0));
    // `StdModel` only looks at the degrees for messages and crossing costs.
    let needs_degrees = RECORD_DETAIL || model.is_kinematic();
    let need_angle_base = needs_degrees || wb.turn_cost != 0.0;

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
                if let Some(a) = accum.as_mut() {
                    a.reset();
                }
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

            if needs_degrees || (nsection == 0 && crossing_possible) {
                let ang = calc_angle(lon0, lat0, lon1, lat1, lon2, lat2);
                (ang.angle_deg, ang.cos_angle)
            } else {
                (0.0, calc_cos_angle(lon0, lat0, lon1, lat1, lon2, lat2))
            }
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

        let mut section_cost = if let Some(model_precomp) = model_precomp {
            model.process_section(
                &mut path.model_state,
                accum.as_mut(),
                &ctx.config,
                &ctx.profile,
                ctx.inverse_direction,
                if nsection == 0 && ctx.config.bike_mode && ctx.config.consider_crossing {
                    source_node_desc
                } else {
                    None
                },
                wb,
                model_precomp,
                dist,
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
                collect_track,
                section_msg.as_mut(),
            )
        } else {
            0.0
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
            m.time = accum.as_ref().map_or(0.0, DetailAccum::total_time) as f32;
            m.energy = accum.as_ref().map_or(0.0, DetailAccum::total_energy) as f32;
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

        if permissive_detour
            && nsection == 0
            && let Some(d) = detail.as_deref_mut()
        {
            // The rest only shows whether the way can be used at all.
            d.first_section_message = section_msg.take();
        }

        if stop_at_endpoint {
            if !apply_nogo_cost(&mut path.cost, nogo_cost) {
                return None;
            }
            path.set_snapped_endpoint(true);
            path.selev = ele2;
            if collect_track
                && let Some(d) = detail
            {
                if let Some(a) = accum {
                    d.accum = a;
                }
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
    if !RECORD_DETAIL {
        let node_access_granted = !model.is_kinematic() && wb.node_access_granted != 0.0;
        let node_desc_id = target_node.desc_id();
        let arena_gen = arena.generation();
        let nb = match node_eval.try_evaluate_by_id_cached(
            node_access_granted,
            arena_gen,
            node_desc_id,
            Some(way_eval.current_outputs()),
        ) {
            Some(nb) => Some(nb),
            None => arena.node_description(target_node).map(|node_desc| {
                node_eval.evaluate_by_id(
                    node_access_granted,
                    arena_gen,
                    node_desc_id,
                    node_desc,
                    Some(way_eval.current_outputs()),
                )
            }),
        };
        if let Some(nb) = nb {
            if nb.initial_cost >= 1_000_000.0 {
                return None;
            }
            if f64::from(nb.initial_cost) + f64::from(path.cost) >= 2_000_000_000.0 {
                return None;
            }
            model.apply_target_node(&mut path.model_state, nb.max_speed, None);
            path.cost += nb.initial_cost as i32;
        }
    } else if let Some(node_desc) = arena.node_description(target_node) {
        let node_access_granted = !model.is_kinematic() && wb.node_access_granted != 0.0;
        let nb = node_eval.evaluate_by_id(
            node_access_granted,
            arena.generation(),
            target_node.desc_id(),
            node_desc,
            Some(way_eval.current_outputs()),
        );
        if nb.initial_cost >= 1_000_000.0 {
            return None;
        }
        if f64::from(nb.initial_cost) + f64::from(path.cost) >= 2_000_000_000.0 {
            return None;
        }
        model.apply_target_node(&mut path.model_state, nb.max_speed, section_msg.as_mut());
        if let Some(m) = section_msg.as_mut() {
            m.linknodecost += nb.initial_cost as i32;
            m.node_key_values = Some(Arc::from(
                ctx.profile
                    .lookups
                    .node
                    .key_value_description(node_access_granted, node_desc),
            ));
        }
        path.cost += nb.initial_cost as i32;
    }

    if collect_track
        && let Some(d) = detail
    {
        if let Some(a) = accum {
            d.accum = a;
        }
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
    divs: ElevationDivs,
    dist: i32,
    delta_h: f64,
    angle: f64,
    cosangle: f64,
    nsection: usize,
    old_prio: i32,
    state: &mut StdModelState,
    detail_accum: Option<&mut DetailAccum>,
    mut message: Option<&mut MessageData>,
) -> f64 {
    let ehbd = &mut state.ehbd;
    let ehbu = &mut state.ehbu;
    let uphill_cost_div = &mut state.uphill_cost_div;
    let downhill_cost_div = &mut state.downhill_cost_div;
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
        && let Some(ndesc) = source_node_desc
        && let Some(crossing_lookup) = profile.crossing_class_lookup.as_ref()
        && let Some(ci) = crossing_lookup.class_index(&profile.lookups.node, ndesc)
    {
        if angle < 0.0 {
            turncost += cfg.cost_to_left_from_h[ci];
        } else if angle > 0.0 {
            turncost += cfg.cost_to_right_from_h[ci];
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
    if DETAIL_MODE
        && let Some(accum) = detail_accum
    {
        match accum {
            DetailAccum::Std {
                total_time,
                total_energy,
                elevation_buffer,
            } => {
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
                let speed = std_speed(cfg, incline, f_roll, max_speed);

                if speed > 0.0 {
                    *total_time += (dist_f / speed) as f32;
                    let energy = dist_f * (cfg.s_c_x * speed * speed + f_roll);
                    if energy > 0.0 {
                        *total_energy += energy as f32;
                    }
                }
            }
            DetailAccum::Kinematic { .. } => {
                debug_assert!(false, "StdModel received Kinematic DetailAccum");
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
    state: &mut KinematicModelState,
    detail_accum: Option<&mut DetailAccum>,
    mut message: Option<&mut MessageData>,
) -> f64 {
    let ekin = &mut state.ekin;
    let floating_angle_left = &mut state.floating_angle_left;
    let floating_angle_right = &mut state.floating_angle_right;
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
    if let Some(accum) = detail_accum {
        match accum {
            DetailAccum::Kinematic {
                total_time,
                total_energy,
            } => {
                *total_time += elapsed_time + extra_time;
                *total_energy += dissipated_energy + dist * fh;
            }
            DetailAccum::Std { .. } => {
                debug_assert!(false, "KinematicModel received Std DetailAccum");
            }
        }
    }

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
    fn compact_bitfield_packs_depth_and_snapped_without_clobbering_flags() {
        let mut s = StdSearchState::seed(NodeId(7), 400);
        assert!(s.get_bit(PATH_START_BIT));
        assert_eq!(s.tree_depth(), 0);
        assert!(!s.snapped_endpoint());
        assert_eq!(s.link_id(), None);

        // Set all 4 lower flag bits, then toggle snapped_endpoint and tree_depth through 0..=3.
        for bit in [
            PATH_START_BIT,
            CAN_LEAVE_DESTINATION_BIT,
            IS_ON_DESTINATION_BIT,
            HAD_DESTINATION_START_BIT,
        ] {
            s.set_bit(bit, true);
        }
        s.set_snapped_endpoint(true);
        s.set_tree_depth(1);
        assert!(s.snapped_endpoint());
        assert_eq!(s.tree_depth(), 1);
        assert!(s.is_on_destination());
        assert!(!s.did_enter_destination_area());

        s.set_tree_depth(5); // saturates at 2
        assert_eq!(s.tree_depth(), 2);
        assert!(s.snapped_endpoint());

        s.set_snapped_endpoint(false);
        assert!(!s.snapped_endpoint());
        assert_eq!(s.tree_depth(), 2);
        assert!(s.get_bit(PATH_START_BIT));
        assert!(s.get_bit(CAN_LEAVE_DESTINATION_BIT));
        assert!(s.get_bit(IS_ON_DESTINATION_BIT));
        assert!(s.get_bit(HAD_DESTINATION_START_BIT));
    }

    #[test]
    fn detail_collector_detour_probe_does_not_mutate_main_accum() {
        let mut main = DetailCollector::new(DetailAccum::Kinematic {
            total_time: 12.5,
            total_energy: 500.0,
        });
        let mut detour = main.detour_from();
        assert!(detour.permissive_detour);
        assert_eq!(detour.accum.total_time(), 12.5);
        assert_eq!(detour.accum.total_energy(), 500.0);
        detour.accum.reset();
        assert_eq!(detour.accum.total_time(), 0.0);
        // Main replay accumulator remains intact.
        assert_eq!(main.accum.total_time(), 12.5);
        assert_eq!(main.accum.total_energy(), 500.0);
        main.accum.reset();
        assert_eq!(main.accum.total_time(), 0.0);
    }

    #[test]
    fn std_and_kinematic_domination_and_elevation_correction() {
        let a = StdSearchState {
            cost: 1000,
            model_state: StdModelState {
                ehbd: 200_000,
                ehbu: 300_000,
                downhill_cost_div: 1_000,
                uphill_cost_div: 1_000,
            },
            ..StdSearchState::seed(NodeId(1), 0)
        };
        let b = StdSearchState {
            cost: 950,
            model_state: StdModelState {
                ehbd: 200_000,
                ehbu: 400_000,
                downhill_cost_div: 1_000,
                uphill_cost_div: 1_000,
            },
            ..StdSearchState::seed(NodeId(1), 0)
        };
        assert_eq!(a.model_state.elevation_correction(), 500);
        // `b` has +100 higher uphill buffer penalty than `a`, so effective threshold is 950 + 100 = 1050.
        assert!(!a.definitely_worse_than(&b));

        let k1 = KinematicSearchState {
            cost: 1101,
            ..KinematicSearchState::seed(NodeId(1), 0)
        };
        let k2 = KinematicSearchState {
            cost: 1000,
            ..KinematicSearchState::seed(NodeId(1), 0)
        };
        assert_eq!(k1.model_state.elevation_correction(), 0);
        assert!(k1.definitely_worse_than(&k2));
        assert!(!k2.definitely_worse_than(&k1));
    }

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

        let mut speeds: Vec<f64> = (1..=24).map(|k| f64::from(k * 5) / 3.6).collect();
        speeds.extend_from_slice(&[0.1, 1.0, -0.0, f64::NAN]);

        for _round in 0..3 {
            for &vl in &speeds {
                let cached = km.breaking_speed(vl);
                let direct = km.compute_breaking_speed(vl);
                assert_eq!(cached.to_bits(), direct.to_bits(), "mismatch for vl={vl}");
            }
        }
    }

    #[test]
    fn definitely_worse_than_saturates_without_overflow() {
        let a = StdSearchState {
            cost: i32::MAX,
            ..StdSearchState::seed(NodeId(1), 0)
        };
        let mut b = StdSearchState {
            cost: i32::MAX - 10,
            ..StdSearchState::seed(NodeId(1), 0)
        };
        b.model_state.ehbu = 1_000_000;
        b.model_state.uphill_cost_div = 1;
        assert!(!a.definitely_worse_than(&b));

        let ka = KinematicSearchState {
            cost: i32::MAX,
            ..KinematicSearchState::seed(NodeId(1), 0)
        };
        let kb = KinematicSearchState {
            cost: i32::MAX - 50,
            ..KinematicSearchState::seed(NodeId(1), 0)
        };
        assert!(!ka.definitely_worse_than(&kb));
    }
}

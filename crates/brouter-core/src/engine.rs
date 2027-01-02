//! 2-pass guided A\* routing engine with alternative routes, roundtrip mode,
//! beeline segments, island detection, and `GetElev`/`GetInfo`.

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Mutex, PoisonError};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use brouter_expressions::{CompiledProfile, NodeEvaluator, WayEvaluator};
#[cfg(not(target_arch = "wasm32"))]
use brouter_mapaccess::io_context::{BlockingWaitYielder, RequestIoHandle, with_yielded_permit};
use brouter_mapaccess::{
    GraphArena, LinkId, MatchedWaypoint, NodeId, NodePairSet, NodesCache, SegmentSource,
    TransferNode, WaypointType,
};
use brouter_util::{
    FastBuildHasher, RawCoord, SegmentGeo, calc_angle, destination, distance,
    lon_lat_to_meter_scales, midpoint, whole_meters,
};

use crate::cache::{LegCacheKey, RoutingCache};
use crate::config::{
    EngineMode, Poi, RoutingConfig, RoutingRequest, SearchContext, SegmentTarget,
};
use crate::error::{Result, RoutingError};
use crate::format::{
    export_filename, format_track, format_waypoints_geojson, format_waypoints_gpx,
};
use crate::misplaced::{self, Cut, Shortcut};
use crate::model::{
    DetailCollector, KinematicModelState, KinematicSearchModel, NO_HOLDER, NO_PARENT, PathModel,
    PathState, PrePath, PreparedLink, SearchModel, SearchModelState, SectionGeoEval,
    StdModelState, StdSearchModel, advance_link, advance_prepared_link,
};
use crate::open_queue::OpenQueue;
use crate::track::{Detour, MessageData, OsmTrack, PathElement};
use crate::voice_hints::process_voice_hints;

const MAX_NODES_ISLAND_CHECK: usize = 500;
const MAX_DYNAMIC_RANGE: f64 = 60_000.0;

#[inline]
fn is_dead_end_target(arena: &GraphArena, source: NodeId, target: NodeId) -> bool {
    for (_, _, t, _) in arena.links_of(target) {
        if t != source {
            return false;
        }
    }
    true
}

#[inline]
fn directed_link_idx(arena: &GraphArena, lid: LinkId, target: NodeId) -> usize {
    let rev = usize::from(arena.link(lid).n1 == target);
    (lid.0 as usize) * 2 + rev
}

#[inline]
fn directed_link_idx_rev(lid: LinkId, is_reverse: bool) -> usize {
    (lid.0 as usize) * 2 + usize::from(is_reverse)
}

/// Sentinel stored in [`LinkStates::states`] for a closed directed link with no open holders.
const LINK_CLOSED: u32 = u32::MAX - 1;

/// Single sparse array indexed by directed link combining the open-holder chain head and the
/// closed flag (state is either `NO_HOLDER`, `LINK_CLOSED`, or a holder slot index), so the
/// successor loop touches one array instead of separate heads and bitset arrays.
#[derive(Debug)]
struct LinkStates {
    states: Vec<u32>,
    touched_dirs: Vec<usize>,
}

impl LinkStates {
    fn new() -> Self {
        Self {
            states: Vec::new(),
            touched_dirs: Vec::new(),
        }
    }

    fn clear(&mut self) {
        for &d in &self.touched_dirs {
            self.states[d] = NO_HOLDER;
        }
        self.touched_dirs.clear();
    }

    #[inline]
    fn ensure_capacity(&mut self, d_idx: usize) {
        if d_idx >= self.states.len() {
            let grown = self.states.len().saturating_add(self.states.len() / 2);
            self.states
                .resize((d_idx + 1).max(grown).max(1024), NO_HOLDER);
        }
    }

    #[inline]
    fn get(&self, d_idx: usize) -> u32 {
        self.states.get(d_idx).copied().unwrap_or(NO_HOLDER)
    }

    #[inline]
    fn is_closed(&self, d_idx: usize) -> bool {
        self.get(d_idx) == LINK_CLOSED
    }

    /// Returns the current head holder chain and marks the directed link closed.
    #[inline]
    fn take_and_close(&mut self, d_idx: usize) -> u32 {
        self.ensure_capacity(d_idx);
        let slot = &mut self.states[d_idx];
        let h = *slot;
        if h == NO_HOLDER {
            self.touched_dirs.push(d_idx);
        }
        *slot = LINK_CLOSED;
        if h == LINK_CLOSED { NO_HOLDER } else { h }
    }

    /// Marks the directed link closed only if it currently has no open holders.
    #[inline]
    fn close_if_open(&mut self, d_idx: usize) {
        self.ensure_capacity(d_idx);
        let slot = &mut self.states[d_idx];
        if *slot == NO_HOLDER {
            self.touched_dirs.push(d_idx);
            *slot = LINK_CLOSED;
        }
    }

    #[inline]
    fn set_head(&mut self, d_idx: usize, head: u32) {
        self.ensure_capacity(d_idx);
        let slot = &mut self.states[d_idx];
        if *slot == NO_HOLDER && head != NO_HOLDER {
            self.touched_dirs.push(d_idx);
        }
        *slot = head;
    }
}

#[derive(Debug)]
struct SearchBuffers {
    outgoing: Vec<(LinkId, NodeId, usize)>,
    holder_buf: Vec<(u32, u32)>,
    transfer_buf: Vec<TransferNode>,
    pre_transfer_buf: Vec<TransferNode>,
    pre_paths: Vec<PrePath>,
    section_evals: Vec<SectionGeoEval>,
}

impl SearchBuffers {
    fn new() -> Self {
        Self {
            outgoing: Vec::new(),
            holder_buf: Vec::new(),
            transfer_buf: Vec::new(),
            pre_transfer_buf: Vec::new(),
            pre_paths: Vec::new(),
            section_evals: Vec::new(),
        }
    }

    fn clear_and_reserve(&mut self) {
        self.outgoing.clear();
        self.holder_buf.clear();
        self.transfer_buf.clear();
        self.pre_transfer_buf.clear();
        self.pre_paths.clear();
        self.section_evals.clear();

        if self.transfer_buf.capacity() < 32 {
            self.transfer_buf.reserve(32);
        }
        if self.pre_transfer_buf.capacity() < 16 {
            self.pre_transfer_buf.reserve(16);
        }
        if self.pre_paths.capacity() < 8 {
            self.pre_paths.reserve(8);
        }
        if self.outgoing.capacity() < 16 {
            self.outgoing.reserve(16);
        }
        if self.holder_buf.capacity() < 8 {
            self.holder_buf.reserve(8);
        }
        if self.section_evals.capacity() < 16 {
            self.section_evals.reserve(16);
        }
    }

    fn prepare_replay(&mut self) {
        self.transfer_buf.clear();
        self.pre_transfer_buf.clear();
        self.pre_paths.clear();
        self.outgoing.clear();
        if self.transfer_buf.capacity() < 32 {
            self.transfer_buf.reserve(32);
        }
        if self.pre_transfer_buf.capacity() < 16 {
            self.pre_transfer_buf.reserve(16);
        }
        if self.pre_paths.capacity() < 8 {
            self.pre_paths.reserve(8);
        }
        if self.outgoing.capacity() < 16 {
            self.outgoing.reserve(16);
        }
    }
}

/// Reusable per-request scratch buffers shared across all `run_astar` calls (island checks,
/// Pass 1/Pass 2, inverse/forward fallback, alternatives, multi-leg) and detailed replay.
///
/// Uses sparse `touched_dirs` / `touched_words` resets so reset cost is strictly `O(touched)`
/// with zero per-call heap allocations after warm-up.
#[derive(Debug)]
struct SearchScratch<S: SearchModelState> {
    open_slab: Vec<PathState<S>>,
    next_holder: Vec<u32>,
    /// Per-slot generation tags; bumped when a slot is recycled so stale queue entries can be
    /// rejected without touching `open_slab`.
    slot_gens: Vec<u32>,
    free_slots: Vec<u32>,
    closed_trace: Vec<SearchTraceNode>,
    open_set: OpenQueue,
    link_states: LinkStates,
    buffers: SearchBuffers,
}

impl<S: SearchModelState> SearchScratch<S> {
    fn new() -> Self {
        Self {
            open_slab: Vec::new(),
            next_holder: Vec::new(),
            slot_gens: Vec::new(),
            free_slots: Vec::new(),
            closed_trace: Vec::new(),
            open_set: OpenQueue::default(),
            link_states: LinkStates::new(),
            buffers: SearchBuffers::new(),
        }
    }

    fn prepare(&mut self, node_limit: Option<usize>) {
        self.link_states.clear();
        self.open_slab.clear();
        self.next_holder.clear();
        self.slot_gens.clear();
        self.free_slots.clear();
        self.closed_trace.clear();
        self.open_set.clear();
        self.buffers.clear_and_reserve();

        let slot_hint = match node_limit {
            Some(limit) => limit.clamp(64, 1024),
            None => 1024,
        };
        if self.open_slab.capacity() < slot_hint {
            self.open_slab.reserve(slot_hint);
        }
        if self.next_holder.capacity() < slot_hint {
            self.next_holder.reserve(slot_hint);
        }
        if self.slot_gens.capacity() < slot_hint {
            self.slot_gens.reserve(slot_hint);
        }
        let free_hint = (slot_hint / 4).max(32);
        if self.free_slots.capacity() < free_hint {
            self.free_slots.reserve(free_hint);
        }
        if self.closed_trace.capacity() < slot_hint {
            self.closed_trace.reserve(slot_hint);
        }
        self.open_set.ensure_capacity(slot_hint);
    }
}

/// Asks the host for a second thread for the next leg. The returned permit is held while that leg
/// is searched; `None` means there is no spare capacity right now.
#[cfg(not(target_arch = "wasm32"))]
pub type LegHelper = Arc<dyn Fn() -> Option<Box<dyn BlockingWaitYielder>> + Send + Sync>;

/// One leg's search result plus the island pairs that search collected.
type LegOutcome = (Result<OsmTrack>, NodePairSet);

/// Outcomes of legs searched at the same time, indexed by leg, and the elevation type of every
/// degree tile the helper thread opened.
#[derive(Default)]
struct ParallelLegs {
    outcomes: Vec<Option<LegOutcome>>,
    elevation_types: HashMap<(i32, i32), u8>,
}

/// Per-request scratch split by monomorphized `PathState` lane.
#[derive(Debug)]
struct EngineScratch {
    std: SearchScratch<StdModelState>,
    kin: SearchScratch<KinematicModelState>,
}

impl EngineScratch {
    fn new() -> Self {
        Self {
            std: SearchScratch::new(),
            kin: SearchScratch::new(),
        }
    }
}

#[inline]
fn alloc_open_slot<M: SearchModelState>(
    open_slab: &mut Vec<PathState<M>>,
    next_holder: &mut Vec<u32>,
    slot_gens: &mut Vec<u32>,
    free_slots: &mut Vec<u32>,
    state: PathState<M>,
    next_h: u32,
) -> u64 {
    if let Some(slot) = free_slots.pop() {
        let idx = slot as usize;
        open_slab[idx] = state;
        next_holder[idx] = next_h;
        (u64::from(slot_gens[idx]) << 32) | u64::from(slot)
    } else {
        let slot = open_slab.len() as u32;
        open_slab.push(state);
        next_holder.push(next_h);
        slot_gens.push(0);
        u64::from(slot)
    }
}

#[inline]
fn recycle_open_slot(slot_gens: &mut [u32], free_slots: &mut Vec<u32>, slot: u32) {
    let tag = &mut slot_gens[slot as usize];
    *tag = tag.wrapping_add(1);
    free_slots.push(slot);
}

/// Compact 12-byte parent-pointer record for closed A\* search states.
///
/// Storing `link` instead of `target` keeps each closed record at 12 bytes while preserving exact
/// parallel-edge identity: walking backwards from the winning terminal `NodeId` via
/// `arena.link(link).target(cur)` recovers each predecessor with zero synthetic root nodes.
#[derive(Debug, Clone, Copy)]
struct SearchTraceNode {
    parent: u32,
    link: LinkId,
    cost: i32,
}

#[derive(Debug, Clone, Copy)]
struct SearchStep {
    from: NodeId,
    to: NodeId,
    link: LinkId,
    cost: i32,
}

/// Winning search path on the active `GraphArena` generation (shared between Pass 1 and Pass 2).
struct SearchGuide {
    steps: Vec<SearchStep>,
    cost: i32,
    /// `directed_link_idx(arena, step.link, step.to) -> step_idx` for interior edges
    /// (excluding partial start/end edges).
    splice_index: HashMap<usize, usize, FastBuildHasher>,
}

/// Reset-proof winning edge descriptor materialized before switching `NodesCache::detailed` to `true`.
#[derive(Debug, Clone)]
struct GuideEdge {
    from: RawCoord,
    to: RawCoord,
    canonical_reverse: bool,
    desc: Vec<u8>,
    geom: Option<Vec<u8>>,
}

impl SearchGuide {
    fn from_steps(steps: Vec<SearchStep>, cost: i32, arena: &GraphArena) -> Self {
        let mut splice_index = if steps.len() > 2 {
            HashMap::with_capacity_and_hasher(steps.len() - 2, FastBuildHasher)
        } else {
            HashMap::default()
        };
        if steps.len() > 2 {
            for (idx, step) in steps.iter().enumerate().take(steps.len() - 1).skip(1) {
                let d_idx = directed_link_idx(arena, step.link, step.to);
                splice_index.entry(d_idx).or_insert(idx);
            }
        }
        Self {
            steps,
            cost,
            splice_index,
        }
    }

    fn from_trace(
        trace: &[SearchTraceNode],
        end_idx: usize,
        end_node: NodeId,
        arena: &GraphArena,
    ) -> Self {
        let mut steps = Vec::new();
        let mut cur_idx = end_idx;
        let mut cur_target = end_node;
        let final_cost = trace[end_idx].cost;
        loop {
            let t = trace[cur_idx];
            let src = arena.link(t.link).target(cur_target);
            steps.push(SearchStep {
                from: src,
                to: cur_target,
                link: t.link,
                cost: t.cost,
            });
            if t.parent == NO_PARENT {
                break;
            }
            cur_target = src;
            cur_idx = t.parent as usize;
        }
        steps.reverse();
        Self::from_steps(steps, final_cost, arena)
    }

    fn materialize_edges(&self, arena: &GraphArena) -> Option<Vec<GuideEdge>> {
        let mut edges = Vec::with_capacity(self.steps.len());
        for &step in &self.steps {
            let link = arena.link(step.link);
            let desc = arena.link_description(link)?.to_vec();
            let geom = arena.link_geometry(link).map(<[u8]>::to_vec);
            edges.push(GuideEdge {
                from: arena.node(step.from).coord,
                to: arena.node(step.to).coord,
                canonical_reverse: link.is_reverse(step.from),
                desc,
                geom,
            });
        }
        Some(edges)
    }
}

fn reverse_guide_edges(edges: &mut [GuideEdge]) {
    edges.reverse();
    for edge in edges.iter_mut() {
        std::mem::swap(&mut edge.from, &mut edge.to);
        edge.canonical_reverse = !edge.canonical_reverse;
    }
}

fn reverse_search_steps(steps: &mut [SearchStep]) {
    steps.reverse();
    for step in steps.iter_mut() {
        std::mem::swap(&mut step.from, &mut step.to);
    }
}

/// Typed result returned by [`RoutingEngine::point_info`].
#[derive(Debug, Clone)]
pub struct PointInfo {
    pub snapped: RawCoord,
    pub selev: i16,
    pub way_tags: Option<String>,
}

impl PointInfo {
    /// Returns elevation in meters, or `None` when elevation data is unavailable (`i16::MIN`).
    pub fn elevation_m(&self) -> Option<f64> {
        (self.selev != i16::MIN).then(|| f64::from(self.selev) / 4.0)
    }
}

/// Result returned by `RoutingEngine::route`.
#[derive(Debug, Clone)]
pub struct RouteOutput {
    pub track: Option<OsmTrack>,
    pub formatted: String,
    pub mime_type: &'static str,
    pub file_name: String,
}

/// Per-alternative reference node sets used for alternative-route penalization.
///
/// `alternatives[alt_idx][leg]` holds packed node IDs for that alternative and leg.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AltRefCache {
    pub alternatives: Vec<Vec<Vec<u64>>>,
}

/// BRouter core routing engine.
pub struct RoutingEngine {
    source: Arc<dyn SegmentSource>,
    profile: Arc<CompiledProfile>,
    cancel: Arc<AtomicBool>,
    now_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    #[cfg(not(target_arch = "wasm32"))]
    leg_helper: Option<LegHelper>,
    route_cache: Option<Arc<dyn RoutingCache>>,
}

impl std::fmt::Debug for RoutingEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingEngine")
            .field("source", &self.source)
            .field("profile", &self.profile)
            .field("cancel", &self.cancel)
            .field("has_route_cache", &self.route_cache.is_some())
            .finish_non_exhaustive()
    }
}

impl RoutingEngine {
    pub fn new(source: Arc<dyn SegmentSource>, profile: Arc<CompiledProfile>) -> Self {
        Self {
            source,
            profile,
            cancel: Arc::new(AtomicBool::new(false)),
            now_ms: None,
            #[cfg(not(target_arch = "wasm32"))]
            leg_helper: None,
            route_cache: None,
        }
    }

    /// Attaches an optional host-provided per-leg cache.
    #[must_use]
    pub fn with_route_cache(mut self, cache: Arc<dyn RoutingCache>) -> Self {
        self.route_cache = Some(cache);
        self
    }

    /// Lets the final route search two legs at the same time while `helper` grants it. Without
    /// one, legs are searched one after the other; the route is the same either way.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn with_leg_helper(mut self, helper: LegHelper) -> Self {
        self.leg_helper = Some(helper);
        self
    }

    /// Supplies a monotonic millisecond clock used to enforce `timeout_ms` on targets without
    /// `std::time::Instant` (such as `wasm32-unknown-unknown`).
    pub fn with_now_ms(mut self, now_ms: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.now_ms = Some(now_ms);
        self
    }

    /// Executes a `RoutingRequest` using an externally owned cancellation flag.
    pub fn route_with_cancel(
        mut self,
        req: &RoutingRequest,
        cancel: Arc<AtomicBool>,
    ) -> Result<RouteOutput> {
        self.cancel = cancel;
        self.route(req)
    }

    /// Executes a routing/roundtrip request while reusing and reporting per-alternative
    /// reference node sets. Returns `None` refs if island recovery changed matching state
    /// during the computation, so callers never persist state that depends on it.
    pub fn route_with_alt_refs(
        mut self,
        req: &RoutingRequest,
        cancel: Arc<AtomicBool>,
        cached_refs: Option<&AltRefCache>,
    ) -> Result<(RouteOutput, Option<AltRefCache>)> {
        self.cancel = cancel;
        match req.engine_mode {
            EngineMode::Routing | EngineMode::Seed => {
                let (track, timode, alt_target, refs) =
                    self.do_routing_track_with_refs(req, cached_refs)?;
                Ok((self.routed_output(track, timode, alt_target, req), refs))
            }
            EngineMode::Roundtrip => {
                let rt_req = self.expand_roundtrip_request(req)?;
                let (track, timode, alt_target, refs) =
                    self.do_routing_track_with_refs(&rt_req, cached_refs)?;
                Ok((self.routed_output(track, timode, alt_target, req), refs))
            }
            EngineMode::GetElev | EngineMode::GetInfo => Ok((self.do_get_info(req)?, None)),
        }
    }

    /// Executes a `RoutingRequest` (`Routing`, `Seed`, `Roundtrip`, `GetElev`, or `GetInfo`).
    pub fn route(&self, req: &RoutingRequest) -> Result<RouteOutput> {
        match req.engine_mode {
            EngineMode::Routing | EngineMode::Seed => self.do_routing(req),
            EngineMode::Roundtrip => self.do_roundtrip(req),
            EngineMode::GetElev | EngineMode::GetInfo => self.do_get_info(req),
        }
    }

    /// Executes a routing or roundtrip request and returns the computed `OsmTrack` directly
    /// without eagerly formatting it to GPX/GeoJSON/KML/CSV.
    pub fn route_track(&self, req: &RoutingRequest) -> Result<OsmTrack> {
        match req.engine_mode {
            EngineMode::Routing | EngineMode::Seed => {
                self.do_routing_track(req).map(|(track, _, _)| track)
            }
            EngineMode::Roundtrip => {
                let rt_req = self.expand_roundtrip_request(req)?;
                self.do_routing_track(&rt_req).map(|(track, _, _)| track)
            }
            EngineMode::GetElev | EngineMode::GetInfo => Err(RoutingError::InvalidRequest(
                "route_track only supports routing and roundtrip modes".into(),
            )),
        }
    }

    fn expand_roundtrip_request(&self, req: &RoutingRequest) -> Result<RoutingRequest> {
        if req.waypoints.is_empty() {
            return Err(RoutingError::InvalidRequest(
                "roundtrip requires at least one start waypoint".into(),
            ));
        }
        let mut rt_req = req.clone();
        rt_req.engine_mode = EngineMode::Routing;

        let start = req.waypoints[0].coord;
        let radius = req.roundtrip_distance_m.unwrap_or(1500.0);
        let base_dir = req
            .roundtrip_direction_deg
            .or_else(|| req.heading.map(f64::from))
            .unwrap_or(45.0);

        if req.allow_same_way_back {
            let (lon2, lat2) = destination(start.ilon, start.ilat, radius, base_dir);
            rt_req.waypoints.push(crate::config::WaypointInput::from_coord(
                "rt1",
                RawCoord::new(lon2, lat2),
            ));
            rt_req.waypoints.push(crate::config::WaypointInput::from_coord("rt_end", start));
        } else {
            let n_pts = req.roundtrip_points.unwrap_or(5).clamp(3, 12);
            let step = 360.0 / n_pts as f64;
            let (cx, cy) = destination(start.ilon, start.ilat, radius, base_dir);
            let opp = (base_dir + 180.0) % 360.0;
            for i in 1..n_pts {
                let ang = (opp + step * i as f64) % 360.0;
                let (px, py) = destination(cx, cy, radius, ang);
                rt_req.waypoints.push(crate::config::WaypointInput::from_coord(
                    format!("rt{i}"),
                    RawCoord::new(px, py),
                ));
            }
            rt_req.waypoints.push(crate::config::WaypointInput::from_coord("rt_end", start));
        }

        Ok(rt_req)
    }

    fn do_roundtrip(&self, req: &RoutingRequest) -> Result<RouteOutput> {
        let rt_req = self.expand_roundtrip_request(req)?;
        self.do_routing(&rt_req)
    }

    fn point_info_in_cache(
        &self,
        coord: RawCoord,
        catching_range: f64,
        include_way_tags: bool,
        way_eval: &mut WayEvaluator,
        cache: &mut NodesCache,
    ) -> Result<PointInfo> {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(RoutingError::Cancelled);
        }
        let mut matched = vec![MatchedWaypoint::new("wpt_info", coord)];
        let island_pairs = NodePairSet::new();
        if !cache.match_waypoints_to_nodes(
            &mut matched,
            catching_range,
            &island_pairs,
            way_eval,
        )? {
            return Err(RoutingError::WaypointNotMapped("wpt_info".into()));
        }
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(RoutingError::Cancelled);
        }

        let mwp = &matched[0];
        let n1_coord = mwp
            .node1
            .ok_or_else(|| RoutingError::WaypointNotMapped("wpt_info".into()))?;
        let n1_id = cache
            .get_start_node(n1_coord, way_eval)?
            .ok_or_else(|| RoutingError::WaypointNotMapped("wpt_info".into()))?;
        let n2_id = match mwp.node2 {
            Some(c2) => cache.get_start_node(c2, way_eval)?,
            None => None,
        };

        let cp = mwp.crosspoint.unwrap_or(coord);

        // Locate the closest matching link `(n1 -> n2)` and its actual transfer subsection so both
        // elevation interpolation and way-tag selection handle curved and parallel links accurately.
        let mut transfer_buf: Vec<TransferNode> = Vec::with_capacity(16);
        let mut best_dist = f64::INFINITY;
        let mut matched_desc: Option<&[u8]> = None;
        let mut interpolated_selev: Option<i16> = None;

        if let Some(id2) = n2_id {
            let n1_ref = cache.arena.node(n1_id);
            let n2_ref = cache.arena.node(id2);
            for (_, link, target, is_rev) in cache.arena.links_of(n1_id) {
                if target != id2 {
                    continue;
                }
                transfer_buf.clear();
                if let Some(geom) = cache.arena.link_geometry(link) {
                    let _ = brouter_mapaccess::decode_geometry(
                        geom,
                        n1_ref.coord,
                        n1_ref.selev,
                        n2_ref.coord,
                        n2_ref.selev,
                        is_rev,
                        &mut transfer_buf,
                    );
                }

                let mut prev_c = n1_ref.coord;
                let mut prev_e = n1_ref.selev;
                for idx in 0..=transfer_buf.len() {
                    let (next_c, next_e) = if idx < transfer_buf.len() {
                        (transfer_buf[idx].coord, transfer_buf[idx].selev)
                    } else {
                        (n2_ref.coord, n2_ref.selev)
                    };
                    let [dlon2m, dlat2m] = lon_lat_to_meter_scales(midpoint(prev_c.ilat, next_c.ilat));
                    let seg = SegmentGeo::new(prev_c, next_c, dlon2m, dlat2m);
                    if let Some(proj) = seg.project_point(cp, best_dist, true)
                        && proj.radius < best_dist
                    {
                        best_dist = proj.radius;
                        matched_desc = cache.arena.link_description(link);
                        // `proj.way_fraction` is measured from `next_c` toward `prev_c`
                        let frac = (1.0 - proj.way_fraction).clamp(0.0, 1.0);
                        interpolated_selev = Some(match (prev_e != i16::MIN, next_e != i16::MIN) {
                            (true, true) => {
                                (f64::from(prev_e) + (f64::from(next_e) - f64::from(prev_e)) * frac)
                                    .round() as i16
                            }
                            (true, false) => prev_e,
                            (false, true) => next_e,
                            (false, false) => i16::MIN,
                        });
                    }
                    prev_c = next_c;
                    prev_e = next_e;
                }
            }
        }

        let way_tags = if include_way_tags {
            if matched_desc.is_none() {
                matched_desc = cache
                    .arena
                    .node(n1_id)
                    .first_link_id()
                    .and_then(|lid| cache.arena.link_description(cache.arena.link(lid)));
            }
            matched_desc.map(|d| self.profile.lookups.way.key_value_description(false, d))
        } else {
            None
        };

        let selev = interpolated_selev.unwrap_or_else(|| cache.arena.node(n1_id).selev);

        Ok(PointInfo {
            snapped: cp,
            selev,
            way_tags,
        })
    }

    /// Snaps `coord` to the nearest routable edge and returns its crosspoint,
    /// interpolated elevation (preserving missing elevation as `i16::MIN`), and matched way tags.
    pub fn point_info(&self, coord: RawCoord, catching_range: f64) -> Result<PointInfo> {
        let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
        let mut cache = NodesCache::new(
            Arc::clone(&self.source),
            self.profile.lookups.lookup_version,
            true,
        );
        self.point_info_in_cache(coord, catching_range, true, &mut way_eval, &mut cache)
    }

    /// Queries point elevation and matched way tags for a batch of coordinates using a shared
    /// `NodesCache` and externally owned cancellation flag.
    pub fn points_info_with_cancel(
        mut self,
        coords: &[RawCoord],
        req: &RoutingRequest,
        cancel: Arc<AtomicBool>,
    ) -> Vec<Result<PointInfo>> {
        self.cancel = cancel;
        let cfg = RoutingConfig::from_profile(&self.profile, req);
        let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
        let mut cache = NodesCache::new(
            Arc::clone(&self.source),
            self.profile.lookups.lookup_version,
            true,
        );
        let mut results = Vec::with_capacity(coords.len());
        for &c in coords {
            let res = self.point_info_in_cache(
                c,
                cfg.waypoint_catching_range,
                true,
                &mut way_eval,
                &mut cache,
            );
            let cancelled = matches!(res, Err(RoutingError::Cancelled));
            results.push(res);
            if cancelled {
                break;
            }
        }
        results
    }

    fn do_get_info(&self, req: &RoutingRequest) -> Result<RouteOutput> {
        if req.waypoints.is_empty() {
            return Err(RoutingError::InvalidRequest(
                "getinfo/getelev requires at least one waypoint".into(),
            ));
        }
        let cfg = RoutingConfig::from_profile(&self.profile, req);
        let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
        let mut cache = NodesCache::new(
            Arc::clone(&self.source),
            self.profile.lookups.lookup_version,
            true,
        );
        let include_way_tags = req.engine_mode != EngineMode::GetElev;
        let mut resolved = Vec::with_capacity(req.waypoints.len());
        for (idx, wp) in req.waypoints.iter().enumerate() {
            let info = self.point_info_in_cache(
                wp.coord,
                cfg.waypoint_catching_range,
                include_way_tags,
                &mut way_eval,
                &mut cache,
            )?;
            let label = if req.waypoints.len() == 1 {
                "wpt_info".to_owned()
            } else if !wp.name.is_empty() {
                wp.name.clone()
            } else {
                format!("wpt_{idx}")
            };
            resolved.push((label, info.snapped, info.selev, info.way_tags));
        }

        let refs: Vec<(&str, RawCoord, i16, Option<&str>)> = resolved
            .iter()
            .map(|(n, c, e, t)| (n.as_str(), *c, *e, t.as_deref()))
            .collect();

        let actual_format = match req.format {
            crate::config::OutputFormat::GeoJson => crate::config::OutputFormat::GeoJson,
            _ => crate::config::OutputFormat::Gpx,
        };
        let formatted = match actual_format {
            crate::config::OutputFormat::GeoJson => format_waypoints_geojson(&refs),
            _ => format_waypoints_gpx(&refs),
        };

        let name = req.track_name.as_deref().unwrap_or("getinfo");
        Ok(RouteOutput {
            track: None,
            formatted,
            mime_type: actual_format.mime_type(false),
            file_name: format!("{name}.{}", actual_format.extension()),
        })
    }

    fn check_cancel_and_timeout(
        &self,
        ctx: &SearchContext,
        timeout_ms: Option<u64>,
        #[cfg(not(target_arch = "wasm32"))] pass_start: Instant,
        clock_start_ms: Option<u64>,
    ) -> Result<()> {
        if self.cancel.load(AtomicOrdering::Relaxed) || ctx.earlier_leg_failed() {
            return Err(RoutingError::Cancelled);
        }
        if let Some(limit_ms) = timeout_ms {
            if let (Some(clock), Some(start_ms)) = (&self.now_ms, clock_start_ms) {
                if clock().saturating_sub(start_ms) > limit_ms {
                    return Err(RoutingError::Timeout(limit_ms));
                }
            } else {
                #[cfg(not(target_arch = "wasm32"))]
                if pass_start.elapsed().as_millis() as u64 > limit_ms {
                    return Err(RoutingError::Timeout(limit_ms));
                }
            }
        }
        Ok(())
    }

    fn routed_output(
        &self,
        track: OsmTrack,
        turn_instruction_mode: crate::config::TurnInstructionMode,
        alt_target: usize,
        req: &RoutingRequest,
    ) -> RouteOutput {
        let formatted = if req.skip_format {
            String::new()
        } else {
            format_track(&track, req.format)
        };
        let file_name = if let Some(name) = &req.track_name {
            format!("{name}.{}", req.format.extension())
        } else {
            let turns =
                req.format == crate::OutputFormat::Gpx && turn_instruction_mode.writes_gpx_waypoints();
            export_filename(
                &self.profile.name,
                track.distance,
                alt_target as u8,
                req.format,
                turns.then_some("turns"),
            )
        };
        RouteOutput {
            track: Some(track),
            formatted,
            mime_type: req.format.mime_type(false),
            file_name,
        }
    }

    fn do_routing(&self, req: &RoutingRequest) -> Result<RouteOutput> {
        let (track, turn_instruction_mode, alt_target) = self.do_routing_track(req)?;
        Ok(self.routed_output(track, turn_instruction_mode, alt_target, req))
    }

    /// Searches `legs` on the caller's thread and, while [`LegHelper`] grants it, on a second one.
    ///
    /// The first leg runs on the caller's state because it continues from the graph that waypoint
    /// matching wove. Every later leg starts from an empty graph, so the helper thread with its
    /// own graph finds the same route. If a leg fails, legs after it may have no usable outcome.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn search_legs_parallel(
        &self,
        legs: &[usize],
        matched: &[MatchedWaypoint],
        cfg: &RoutingConfig,
        ref_tracks: &[Option<OsmTrack>],
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<ParallelLegs> {
        let Some((leg_helper, first_permit)) = self
            .leg_helper
            .as_ref()
            .and_then(|helper| Some((helper, helper()?)))
        else {
            return Ok(ParallelLegs::default());
        };
        let heading = ctx.start_direction;
        let nogos = ctx.all_nogos().to_vec();
        let io_context = RequestIoHandle::current();
        let next = AtomicUsize::new(1);
        let first_failed = Arc::new(AtomicUsize::new(usize::MAX));
        // Legs after a failed one are not needed any more.
        let claim = || {
            let leg = *legs.get(next.fetch_add(1, AtomicOrdering::Relaxed))?;
            let needed = leg < first_failed.load(AtomicOrdering::Relaxed)
                && !self.cancel.load(AtomicOrdering::Relaxed);
            needed.then_some(leg)
        };
        let found = Mutex::new(ParallelLegs {
            outcomes: (1..matched.len()).map(|_| None).collect(),
            elevation_types: HashMap::new(),
        });
        let lock = || found.lock().unwrap_or_else(PoisonError::into_inner);

        let search = |leg: usize,
                      model: &PathModel,
                      ctx: &mut SearchContext,
                      cache: &mut NodesCache,
                      way_eval: &mut WayEvaluator,
                      node_eval: &mut NodeEvaluator,
                      scratch: &mut EngineScratch| {
            let mut pairs = island_pairs.clone();
            ctx.earlier_failure = Some((Arc::clone(&first_failed), leg));
            let res = self.search_routed_leg(
                &matched[leg],
                &matched[leg + 1],
                cfg.inverse_routing,
                leg == 0 && heading.is_some(),
                ref_tracks[leg].as_ref(),
                model,
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut pairs,
                scratch,
            );
            ctx.earlier_failure = None;
            if res.is_err() {
                first_failed.fetch_min(leg, AtomicOrdering::Relaxed);
            }
            lock().outcomes[leg] = Some((res, pairs));
        };

        std::thread::scope(|scope| {
            let helper = scope.spawn(|| {
                let mut ctx =
                    SearchContext::new(Arc::clone(&self.profile), cfg.clone(), nogos, heading);
                let mut cache = NodesCache::new(
                    Arc::clone(&self.source),
                    self.profile.lookups.lookup_version,
                    false,
                );
                let model = PathModel::from_profile(&self.profile);
                let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
                let mut node_eval = NodeEvaluator::new(Arc::clone(&self.profile));
                let mut scratch = EngineScratch::new();
                // Asking again before every leg hands the core to a waiting request.
                let mut permit = Some(first_permit);
                while let Some(permit) = permit.take().or_else(|| leg_helper())
                    && let Some(leg) = claim()
                {
                    let _held = RequestIoHandle::enter(io_context.as_ref(), permit);
                    search(
                        leg,
                        &model,
                        &mut ctx,
                        &mut cache,
                        &mut way_eval,
                        &mut node_eval,
                        &mut scratch,
                    );
                }
                lock().elevation_types.extend(cache.elevation_types());
            });
            let mut leg = legs.first().copied();
            while let Some(current) = leg {
                search(current, model, ctx, cache, way_eval, node_eval, scratch);
                leg = claim();
            }
            // The helper may need a permit to go on after a map download. Holding ours while
            // waiting for it could leave two requests waiting for each other.
            let (joined, has_permit) = if helper.is_finished() {
                (helper.join(), true)
            } else {
                with_yielded_permit(|| helper.join())
            };
            if let Err(panic) = joined {
                std::panic::resume_unwind(panic);
            }
            // Without a permit the time is up or the request was cancelled. A cancelled search
            // may also have left legs out.
            if !has_permit || self.cancel.load(AtomicOrdering::Relaxed) {
                return Err(RoutingError::Cancelled);
            }
            Ok(())
        })?;
        Ok(found.into_inner().unwrap_or_else(PoisonError::into_inner))
    }

    fn do_routing_track(
        &self,
        req: &RoutingRequest,
    ) -> Result<(OsmTrack, crate::config::TurnInstructionMode, usize)> {
        self.do_routing_track_with_refs(req, None)
            .map(|(track, timode, alt_target, _)| (track, timode, alt_target))
    }

    fn do_routing_track_with_refs(
        &self,
        req: &RoutingRequest,
        cached_refs: Option<&AltRefCache>,
    ) -> Result<(OsmTrack, crate::config::TurnInstructionMode, usize, Option<AltRefCache>)> {
        if req.waypoints.len() < 2 {
            return Err(RoutingError::InvalidRequest(
                "at least 2 waypoints are required".into(),
            ));
        }

        let cfg = RoutingConfig::from_profile(&self.profile, req);
        let model = PathModel::from_profile(&self.profile);
        let mut ctx = SearchContext::new(
            Arc::clone(&self.profile),
            cfg.clone(),
            req.nogos.clone(),
            req.heading,
        );

        let mut way_eval = WayEvaluator::new(Arc::clone(&self.profile));
        let mut node_eval = NodeEvaluator::new(Arc::clone(&self.profile));
        let mut cache = NodesCache::new(
            Arc::clone(&self.source),
            self.profile.lookups.lookup_version,
            false,
        );

        let alt_target = req.alternative_idx.min(3) as usize;
        let cached_prefix = cached_refs
            .map(|refs| refs.alternatives.len().min(alt_target))
            .unwrap_or(0);
        let request_has_direct = req.waypoints.iter().any(|w| w.is_direct);
        let mut island_frozen = false;
        let mut island_pairs = NodePairSet::new();
        let mut scratch = EngineScratch::new();

        // Outer island-recovery loop (up to 5 freeze cycles matching upstream RoutingEngine)
        let mut final_track: Option<OsmTrack> = None;
        let mut result_refs: Option<AltRefCache> = None;
        let mut final_pending_legs: Vec<(LegCacheKey, Arc<OsmTrack>)> = Vec::new();
        'island_retry: for _retry in 0..6 {
            // Match waypoints (retrying with dynamic range if enabled)
            let mut matched =
                self.match_all_waypoints(req, &cfg, &mut cache, &mut way_eval, &island_pairs)?;
            ctx.check_matched_waypoints_against_nogos(&mut matched)?;

            // Bounded island connectivity check (inverse direction, MAX_NODES_ISLAND_CHECK)
            let mut island_hit = false;
            ctx.start_direction_valid = false;
            ctx.inverse_direction = !cfg.inverse_routing;
            for leg in 0..matched.len() - 1 {
                if matched[leg].wpt_type == WaypointType::Direct {
                    continue;
                }
                let (s_wp, e_wp) = if cfg.inverse_routing {
                    (&matched[leg], &matched[leg + 1])
                } else {
                    (&matched[leg + 1], &matched[leg])
                };
                ctx.clean_nogo_list(&[
                    s_wp.crosspoint.unwrap_or(s_wp.waypoint),
                    e_wp.crosspoint.unwrap_or(e_wp.waypoint),
                ]);
                let check_res = self.run_astar(
                    s_wp,
                    e_wp,
                    0.0,
                    None,
                    None,
                    Some(MAX_NODES_ISLAND_CHECK),
                    &model,
                    &mut ctx,
                    &mut cache,
                    &mut way_eval,
                    &mut node_eval,
                    &mut island_pairs,
                    &mut scratch,
                );
                ctx.restore_nogo_list();
                match check_res? {
                    AstarOutcome::Island if try_freeze_island(&mut island_pairs, s_wp) => {
                        island_hit = true;
                        break;
                    }
                    // Every road around this point is cut off. The full search would visit all
                    // roads that can be reached from the other end before it fails as well.
                    AstarOutcome::Island | AstarOutcome::NotFound => {
                        let end = if cfg.inverse_routing { "start" } else { "target" };
                        return Err(RoutingError::NoTrackFound(format!(
                            "{end} island detected for section {leg}"
                        )));
                    }
                    AstarOutcome::Found(_) | AstarOutcome::NodeLimitReached => {}
                }
            }
            ctx.inverse_direction = false;
            if island_hit {
                island_frozen = true;
                continue 'island_retry;
            }

            let n_legs = matched.len() - 1;
            // Waypoints inside a hard no-go area were dropped above, so count the actual legs.
            let reuse_cached = !island_frozen
                && cached_refs.is_some_and(|refs| {
                    refs.alternatives
                        .iter()
                        .take(cached_prefix)
                        .all(|alt| alt.len() == n_legs)
                });
            let start_alt = if reuse_cached { cached_prefix } else { 0 };
            let mut ref_tracks: Vec<Option<OsmTrack>> = vec![None; n_legs];
            let mut alt_ref_results: Vec<Vec<Vec<u64>>> = Vec::with_capacity(alt_target + 1);
            if reuse_cached {
                for alt_idx in 0..start_alt {
                    let legs = &cached_refs.unwrap().alternatives[alt_idx];
                    for (leg, node_ids) in legs.iter().enumerate() {
                        if !node_ids.is_empty() {
                            ref_tracks[leg]
                                .get_or_insert_with(|| OsmTrack::new("ref"))
                                .node_set
                                .extend(node_ids.iter().copied());
                        }
                    }
                    alt_ref_results.push(legs.clone());
                }
            }
            let mut retry_for_island = false;
            let mut pending_legs: Vec<(LegCacheKey, Arc<OsmTrack>)> = Vec::new();

            for alt_idx in start_alt..=alt_target {
                if self.cancel.load(AtomicOrdering::Relaxed) {
                    return Err(RoutingError::Cancelled);
                }

                let is_final_alt = alt_idx == alt_target;
                let mut total_track = if is_final_alt {
                    Some(OsmTrack::new(req.track_name.clone().unwrap_or_else(|| {
                        format!("brouter_{}_{alt_idx}", self.profile.name)
                    })))
                } else {
                    None
                };
                let mut alt_leg_ids: Vec<Vec<u64>> = Vec::with_capacity(n_legs);

                // The first leg starts from the graph that matching wove for all points, so
                // its choice between equally good paths can depend on the other points.
                // Later legs start from an empty graph and depend only on their key.
                let use_leg_cache = is_final_alt
                    && alt_idx == 0
                    && !island_frozen
                    && !request_has_direct
                    && self.route_cache.is_some();
                let mut leg_keys: Vec<Option<LegCacheKey>> = (0..n_legs)
                    .map(|leg| {
                        (use_leg_cache && leg > 0).then(|| {
                            let ref_nodes = ref_tracks[leg].as_ref().map(|track| {
                                let mut ids: Vec<u64> = track.node_set.iter().copied().collect();
                                ids.sort_unstable();
                                ids
                            });
                            LegCacheKey::from_request(
                                &cfg,
                                &req.nogos,
                                &matched[leg],
                                &matched[leg + 1],
                                false,
                                ctx.start_direction,
                                ref_nodes.as_deref(),
                            )
                        })
                    })
                    .collect();
                let mut cached_legs: Vec<Option<Arc<OsmTrack>>> = leg_keys
                    .iter()
                    .map(|key| self.route_cache.as_ref()?.get_leg(key.as_ref()?))
                    .collect();

                #[allow(unused_mut, reason = "never filled on targets without threads")]
                let mut parallel = ParallelLegs::default();
                #[cfg(not(target_arch = "wasm32"))]
                if is_final_alt && self.leg_helper.is_some() && !self.profile.depends_on_order() {
                    let legs: Vec<usize> = (0..n_legs)
                        .filter(|&leg| {
                            matched[leg].wpt_type != WaypointType::Direct
                                && cached_legs[leg].is_none()
                        })
                        .collect();
                    if legs.len() > 1 {
                        parallel = self.search_legs_parallel(
                            &legs,
                            &matched,
                            &cfg,
                            &ref_tracks,
                            &model,
                            &mut ctx,
                            &mut cache,
                            &mut way_eval,
                            &mut node_eval,
                            &island_pairs,
                            &mut scratch,
                        )?;
                    }
                }

                for leg in 0..n_legs {
                    let start_wp = &matched[leg];
                    let end_wp = &matched[leg + 1];
                    let heading_valid = leg == 0 && ctx.start_direction.is_some();
                    let is_direct = start_wp.wpt_type == WaypointType::Direct;

                    if is_direct {
                        alt_leg_ids.push(Vec::new());
                        if is_final_alt {
                            let seg = build_beeline_segment(start_wp, end_wp, leg + 1, &model, &cfg);
                            let tt = total_track.as_mut().unwrap();
                            if leg > 0 {
                                matched[leg].index_in_track = tt.nodes.len().saturating_sub(1);
                            }
                            tt.append_track(seg);
                        }
                        continue;
                    }

                    let leg_res = if let Some(cached) = cached_legs[leg].take() {
                        if self.cancel.load(AtomicOrdering::Relaxed) {
                            return Err(RoutingError::Cancelled);
                        }
                        // A completed leg search leaves `cache.detailed = true`, so the next
                        // uncached leg resets the woven graph; reproduce that state without
                        // running the search.
                        cache.detailed = true;
                        ctx.inverse_direction = false;
                        ctx.start_direction_valid = false;
                        ctx.restore_nogo_list();
                        ctx.unset_waypoint();
                        let seg = (*cached).clone();
                        cache.ensure_tile_metadata_for_coords(
                            seg.nodes.iter().map(|n| n.coord),
                        )?;
                        Ok(Some(seg))
                    } else if is_final_alt {
                        let outcome = parallel.outcomes.get_mut(leg).and_then(Option::take);
                        let res = if let Some((res, pairs)) = outcome {
                            island_pairs = pairs;
                            res
                        } else {
                            self.search_routed_leg(
                                start_wp,
                                end_wp,
                                cfg.inverse_routing,
                                heading_valid,
                                ref_tracks[leg].as_ref(),
                                &model,
                                &mut ctx,
                                &mut cache,
                                &mut way_eval,
                                &mut node_eval,
                                &mut island_pairs,
                                &mut scratch,
                            )
                        };
                        match res {
                            Ok(seg) => {
                                if let Some(key) = leg_keys[leg].take() {
                                    pending_legs.push((key, Arc::new(seg.clone())));
                                }
                                Ok(Some(seg))
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        // Intermediate alternative (`alt_idx < alt_target`): keep
                        // `cache.detailed = false` and populate `ref_tracks[leg].node_set`
                        // directly from the winning `SearchGuide` without resetting the
                        // woven graph cache or running detailed telemetry/detour replay.
                        self.search_routed_leg_ref_nodes(
                            start_wp,
                            end_wp,
                            cfg.inverse_routing,
                            heading_valid,
                            ref_tracks[leg].as_ref(),
                            &model,
                            &mut ctx,
                            &mut cache,
                            &mut way_eval,
                            &mut node_eval,
                            &mut island_pairs,
                            &mut scratch,
                        )
                        .map(|node_ids| {
                            let rt = ref_tracks[leg].get_or_insert_with(|| OsmTrack::new("ref"));
                            rt.node_set.extend(node_ids.iter().copied());
                            alt_leg_ids.push(node_ids);
                            None
                        })
                    };

                    match leg_res {
                        Ok(Some(mut seg)) => {
                            if is_final_alt {
                                alt_leg_ids
                                    .push(seg.nodes.iter().map(|n| n.coord.pack_id()).collect());
                            }
                            let tt = total_track.as_mut().unwrap();
                            let range = ctx.config.waypoint_catching_range;
                            let may_leave_out = cfg.correct_misplaced_via_points
                                && leg > 0
                                && matched[leg - 1].wpt_type != WaypointType::Direct
                                && !req.allow_same_way_back
                                && !is_wanted_stop(&matched[leg], &req.pois, range);
                            if may_leave_out
                                && let Some(cut) = self.leave_out_stop(
                                    tt,
                                    &mut seg,
                                    last_wanted_point(&matched[..leg], &req.pois, range),
                                    &model,
                                    &mut ctx,
                                    &mut cache,
                                    &mut way_eval,
                                    &mut node_eval,
                                    &mut island_pairs,
                                    &mut scratch,
                                )?
                            {
                                matched[leg].corrected_point = tt.nodes.last().map(|n| n.coord);
                                for earlier in &mut matched[1..leg] {
                                    if earlier.index_in_track > cut {
                                        earlier.index_in_track = cut;
                                        earlier.corrected_point = Some(tt.nodes[cut].coord);
                                    }
                                }
                            }
                            if leg > 0 {
                                matched[leg].index_in_track = tt.nodes.len().saturating_sub(1);
                            }
                            tt.append_track(seg);
                        }
                        Ok(None) => {}
                        Err(RoutingError::NoTrackFound(ref msg)) if msg == "__ISLAND__" => {
                            let island_wp = if cfg.inverse_routing {
                                end_wp
                            } else {
                                start_wp
                            };
                            if try_freeze_island(&mut island_pairs, island_wp) {
                                retry_for_island = true;
                                break;
                            }
                            return Err(RoutingError::NoTrackFound("island detected".into()));
                        }
                        Err(e) => return Err(e),
                    }
                }

                if retry_for_island {
                    island_frozen = true;
                    continue 'island_retry;
                }
                alt_ref_results.push(alt_leg_ids);

                if let Some(mut tt) = total_track {
                    // Interpolate missing bridge/tunnel/beeline elevations before recalc
                    tt.post_elevation_check();

                    // Per-point elevation filter (1-sec LiDAR => 5m, 3-sec SRTM => 10m)
                    tt.recalc_stats_with_filter(|c| {
                        let tile = (c.ilon / 1_000_000, c.ilat / 1_000_000);
                        let elevation_type = parallel
                            .elevation_types
                            .get(&tile)
                            .copied()
                            .unwrap_or_else(|| cache.elevation_type(c.ilon, c.ilat));
                        if elevation_type == 1 { 5.0 } else { 10.0 }
                    });
                    if let Some(last_wp) = matched.last_mut() {
                        last_wp.index_in_track = tt.nodes.len().saturating_sub(1);
                    }
                    tt.matched_waypoints = matched.clone();
                    tt.pois = req.pois.clone();
                    tt.export_waypoints = req.export_waypoints;
                    tt.export_corrected_waypoints = req.export_corrected_waypoints;
                    tt.show_speed_profile = cfg.show_speed_profile;
                    tt.show_time = cfg.show_time;

                    process_voice_hints(
                        &mut tt,
                        cfg.turn_instruction_mode,
                        cfg.turn_instruction_roundabouts,
                        cfg.turn_instruction_catching_range,
                        cfg.car_mode,
                        cfg.bike_mode,
                    );
                    tt.build_indices();
                    final_track = Some(tt);
                }
            }
            if !island_frozen && alt_ref_results.len() == alt_target + 1 {
                result_refs = Some(AltRefCache {
                    alternatives: alt_ref_results,
                });
            }
            final_pending_legs = pending_legs;
            break 'island_retry;
        }

        let track = final_track.ok_or_else(|| RoutingError::NoTrackFound("empty result".into()))?;
        if !island_frozen
            && let Some(cache_impl) = self.route_cache.as_ref()
        {
            for (key, track) in final_pending_legs {
                cache_impl.insert_leg(key, track);
            }
        }
        Ok((track, cfg.turn_instruction_mode, alt_target, result_refs))
    }

    fn match_all_waypoints(
        &self,
        req: &RoutingRequest,
        cfg: &RoutingConfig,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        island_pairs: &NodePairSet,
    ) -> Result<Vec<MatchedWaypoint>> {
        let mut matched: Vec<MatchedWaypoint> = req
            .waypoints
            .iter()
            .map(|w| {
                let mut mwp = MatchedWaypoint::new(&w.name, w.coord);
                if w.is_direct {
                    mwp.wpt_type = WaypointType::Direct;
                } else if w.is_meeting {
                    mwp.wpt_type = WaypointType::Meeting;
                }
                mwp
            })
            .collect();

        cache.reset_graph();
        cache.detailed = false;
        let mut ok = cache.match_waypoints_to_nodes(
            &mut matched,
            cfg.waypoint_catching_range,
            island_pairs,
            way_eval,
        )?;

        if !ok && cfg.use_dynamic_distance {
            cache.reset_graph();
            ok = cache.match_waypoints_to_nodes(
                &mut matched,
                -MAX_DYNAMIC_RANGE,
                island_pairs,
                way_eval,
            )?;
        }

        if !ok
            && let Some(missing) = matched.iter().find(|m| m.crosspoint.is_none())
        {
            return Err(RoutingError::WaypointNotMapped(missing.name.clone()));
        }
        Ok(matched)
    }

    /// If the route turns back at a via point that is only a little beside it, cuts off the way
    /// there (`tt`) and back (`seg`). If so, returns the index of the last point of `tt` that is
    /// left; new ones may follow in a roundabout. Never cuts before the point `keep` of `tt`.
    #[allow(clippy::too_many_arguments)]
    fn leave_out_stop(
        &self,
        tt: &mut OsmTrack,
        seg: &mut OsmTrack,
        keep: usize,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<Option<usize>> {
        let range = ctx.config.waypoint_catching_range;
        let max_distance = ctx.config.correct_misplaced_via_points_distance;
        let after_keep = |cut: Cut| Cut { to: cut.to + keep, ..cut };
        let cut = match misplaced::find_shortcut(&tt.nodes[keep..], &seg.nodes, max_distance) {
            None => return Ok(None),
            Some(Shortcut::Joined(cut)) => {
                let cut = after_keep(cut);
                misplaced::join(tt, seg, cut);
                return Ok(Some(cut.to));
            }
            Some(Shortcut::AlongRoundabout(cut)) => after_keep(cut),
        };

        // Search from the piece of the roundabout before the exit to the one after the entry.
        let middle = |a: &PathElement, b: &PathElement| {
            RawCoord::new(midpoint(a.coord.ilon, b.coord.ilon), midpoint(a.coord.ilat, b.coord.ilat))
        };
        let (exit, entry) = (&tt.nodes[cut.to], &seg.nodes[cut.from]);
        let mut ends = [
            MatchedWaypoint::new("exit", middle(&tt.nodes[cut.to - 1], exit)),
            MatchedWaypoint::new("entry", middle(entry, &seg.nodes[cut.from + 1])),
        ];
        cache.reset_graph();
        cache.detailed = false;
        if !cache.match_waypoints_to_nodes(&mut ends, range, island_pairs, way_eval)? {
            return Ok(None);
        }
        let way = self.search_routed_leg(
            &ends[0], &ends[1], false, false, None, model, ctx, cache, way_eval, node_eval,
            island_pairs, scratch,
        );
        let way = match way {
            Err(RoutingError::NoTrackFound(_)) => return Ok(None),
            way => way?,
        };
        let Some(piece) = misplaced::roundabout_piece(way, [exit, entry]) else {
            return Ok(None);
        };
        misplaced::cut_end(tt, cut.to);
        tt.detours.retain(|d| d.node < cut.to);
        tt.append_track(piece);
        misplaced::cut_start(seg, cut.from);
        seg.detours.retain(|d| d.node > 0);
        Ok(Some(cut.to))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<OsmTrack> {
        ctx.clean_nogo_list(&[
            start_wp.crosspoint.unwrap_or(start_wp.waypoint),
            end_wp.crosspoint.unwrap_or(end_wp.waypoint),
        ]);
        let res = self.search_routed_leg_inner(
            start_wp,
            end_wp,
            inverse_routing,
            heading_valid,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
            scratch,
        );
        ctx.inverse_direction = false;
        ctx.start_direction_valid = false;
        ctx.restore_nogo_list();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg_inner(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<OsmTrack> {
        if inverse_routing {
            match self.search_guide_edges(
                start_wp,
                end_wp,
                true,
                heading_valid,
                ref_track,
                model,
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                scratch,
            ) {
                Ok(mut guide_edges) => {
                    reverse_guide_edges(&mut guide_edges);
                    ctx.inverse_direction = false;
                    ctx.start_direction_valid = heading_valid;
                    if let Some(track) = self.replay_guide_detailed(
                        start_wp,
                        end_wp,
                        &guide_edges,
                        ref_track,
                        model,
                        ctx,
                        cache,
                        way_eval,
                        node_eval,
                        scratch,
                    )? {
                        return Ok(track);
                    }
                }
                // If inverse search fails to find a route (e.g. asymmetric node access during
                // inverse traversal), fall back cleanly to forward search while propagating
                // cancellation, timeout, and map-access errors immediately.
                Err(RoutingError::NoTrackFound(_)) => {}
                Err(e) => return Err(e),
            }
        }

        let fwd_edges = self.search_guide_edges(
            start_wp,
            end_wp,
            false,
            heading_valid,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
            scratch,
        )?;
        ctx.inverse_direction = false;
        ctx.start_direction_valid = heading_valid;
        self.replay_guide_detailed(
            start_wp,
            end_wp,
            &fwd_edges,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            scratch,
        )?
        .ok_or_else(|| RoutingError::NoTrackFound("re-tracking failed".into()))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg_ref_nodes(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<Vec<u64>> {
        ctx.clean_nogo_list(&[
            start_wp.crosspoint.unwrap_or(start_wp.waypoint),
            end_wp.crosspoint.unwrap_or(end_wp.waypoint),
        ]);
        let res = self.search_routed_leg_ref_nodes_inner(
            start_wp,
            end_wp,
            inverse_routing,
            heading_valid,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
            scratch,
        );
        ctx.inverse_direction = false;
        ctx.start_direction_valid = false;
        ctx.restore_nogo_list();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg_ref_nodes_inner(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<Vec<u64>> {
        if inverse_routing {
            match self.search_guide(
                start_wp,
                end_wp,
                true,
                heading_valid,
                ref_track,
                model,
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                scratch,
            ) {
                Ok(mut guide) => {
                    reverse_search_steps(&mut guide.steps);
                    ctx.inverse_direction = false;
                    ctx.start_direction_valid = heading_valid;
                    if self.validate_guide_forward_lightweight(
                        start_wp,
                        end_wp,
                        &guide.steps,
                        ref_track,
                        model,
                        ctx,
                        cache,
                        way_eval,
                        node_eval,
                        scratch,
                    )? {
                        return collect_guide_ref_nodes(
                            self,
                            ctx,
                            start_wp,
                            end_wp,
                            &guide.steps,
                            &cache.arena,
                        );
                    }
                }
                Err(RoutingError::NoTrackFound(_)) => {}
                Err(e) => return Err(e),
            }
        }

        let guide = self.search_guide(
            start_wp,
            end_wp,
            false,
            heading_valid,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
            scratch,
        )?;
        collect_guide_ref_nodes(self, ctx, start_wp, end_wp, &guide.steps, &cache.arena)
    }

    /// Validates a reversed inverse `SearchGuide` in forward direction on the existing
    /// `cache.detailed == false` graph (no graph reset, no `MessageData`, no voice-hint detours).
    #[allow(clippy::too_many_arguments)]
    fn validate_guide_forward_lightweight(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        steps: &[SearchStep],
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        scratch: &mut EngineScratch,
    ) -> Result<bool> {
        match model {
            PathModel::Std => self.validate_guide_forward_lightweight_typed(
                start_wp,
                end_wp,
                steps,
                ref_track,
                &StdSearchModel,
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.std.buffers,
            ),
            PathModel::Kinematic(params) => self.validate_guide_forward_lightweight_typed(
                start_wp,
                end_wp,
                steps,
                ref_track,
                &KinematicSearchModel {
                    params,
                    no_cost: false,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.kin.buffers,
            ),
            PathModel::KinematicNoCost(params) => self.validate_guide_forward_lightweight_typed(
                start_wp,
                end_wp,
                steps,
                ref_track,
                &KinematicSearchModel {
                    params,
                    no_cost: true,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.kin.buffers,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_guide_forward_lightweight_typed<M: SearchModel>(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        steps: &[SearchStep],
        ref_track: Option<&OsmTrack>,
        model: &M,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        buffers: &mut SearchBuffers,
    ) -> Result<bool> {
        if steps.is_empty() {
            return Ok(false);
        }
        buffers.prepare_replay();
        let SearchBuffers {
            outgoing,
            transfer_buf,
            pre_transfer_buf,
            pre_paths,
            ..
        } = buffers;

        let timeout_ms = ctx.config.timeout_ms;
        #[cfg(not(target_arch = "wasm32"))]
        let pass_start = Instant::now();
        let clock_start_ms = self.now_ms.as_ref().map(|f| f());

        let start_cp = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
        let end_cp = end_wp.crosspoint.unwrap_or(end_wp.waypoint);

        let first_from = steps[0].from;
        if cache.arena.node(first_from).is_hollow() {
            let fc = cache.arena.node(first_from).coord;
            cache.load_tile_for(fc.ilon, fc.ilat, way_eval, None, false)?;
        }
        let mut cur_state =
            PathState::<M::State>::seed(first_from, cache.arena.node(first_from).selev);
        let mut prev_node: Option<NodeId> = None;

        let n_steps = steps.len();
        for (step_idx, step) in steps.iter().enumerate() {
            if (step_idx & 255) == 0 {
                self.check_cancel_and_timeout(
                    ctx,
                    timeout_ms,
                    #[cfg(not(target_arch = "wasm32"))]
                    pass_start,
                    clock_start_ms,
                )?;
            }

            let cur_node = cur_state.target_node;
            if cur_node != step.from {
                return Ok(false);
            }
            if cache.arena.node(step.to).is_hollow() {
                let tc = cache.arena.node(step.to).coord;
                cache.load_tile_for(tc.ilon, tc.ilat, way_eval, None, false)?;
            }

            pre_paths.clear();
            if step_idx > 0 && model.is_kinematic() && cur_state.origin_lon != -1 {
                cache.expand_hollow_targets(cur_node, way_eval)?;
                outgoing.clear();
                outgoing.extend(cache.arena.links_of(cur_node).map(|(l, _, t, is_rev)| {
                    (l, t, directed_link_idx_rev(l, is_rev))
                }));
                let src_prev = prev_node.unwrap_or(cur_node);
                compute_kinematic_prepaths(
                    &cache.arena,
                    cur_node,
                    src_prev,
                    cur_state.origin_lon,
                    cur_state.origin_lat,
                    outgoing,
                    ctx.inverse_direction,
                    way_eval,
                    pre_transfer_buf,
                    pre_paths,
                );
            }

            let is_first = step_idx == 0;
            let is_last = step_idx + 1 == n_steps;
            if is_first {
                let pending = is_last.then_some(SegmentTarget {
                    coord: end_cp,
                    radius: 1.5,
                });
                ctx.set_waypoint(
                    SegmentTarget {
                        coord: start_cp,
                        radius: 1.5,
                    },
                    pending,
                    false,
                );
            } else if is_last {
                ctx.set_waypoint(
                    SegmentTarget {
                        coord: end_cp,
                        radius: 1.5,
                    },
                    None,
                    true,
                );
            }

            let next_opt = advance_link(
                &cur_state,
                step.link,
                &cache.arena,
                model,
                ctx,
                way_eval,
                node_eval,
                if is_first { None } else { ref_track },
                pre_paths,
                None,
                transfer_buf,
            );
            let start_ok = !is_first || ctx.start_matched;
            if is_first || is_last {
                ctx.unset_waypoint();
            }

            let Some(next_state) = next_opt else {
                return Ok(false);
            };
            if !start_ok || (is_last && !next_state.snapped_endpoint()) {
                return Ok(false);
            }
            prev_node = Some(cur_node);
            cur_state = next_state;
        }

        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_guide(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<SearchGuide> {
        let (s_wp, e_wp) = if inverse_routing {
            ctx.inverse_direction = true;
            ctx.start_direction_valid = false;
            (end_wp, start_wp)
        } else {
            ctx.inverse_direction = false;
            ctx.start_direction_valid = heading_valid;
            (start_wp, end_wp)
        };

        let mut guide: Option<SearchGuide> = None;
        let coeffs = [ctx.config.pass1_coefficient, ctx.config.pass2_coefficient];

        for (pass_idx, &air_factor) in coeffs.iter().enumerate() {
            if air_factor < 0.0 {
                continue;
            }
            match self.run_astar(
                s_wp,
                e_wp,
                air_factor,
                guide.as_ref(),
                ref_track,
                None,
                model,
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                scratch,
            )? {
                AstarOutcome::Found(g) => {
                    guide = Some(g);
                }
                AstarOutcome::Island => {
                    // Preserve a valid Pass 1 guide instead of falsely triggering island recovery
                    // when Pass 2 pruned its frontier.
                    if guide.is_none() {
                        return Err(RoutingError::NoTrackFound("__ISLAND__".into()));
                    }
                }
                AstarOutcome::NotFound | AstarOutcome::NodeLimitReached => {
                    if guide.is_none() {
                        return Err(RoutingError::NoTrackFound(format!("pass {pass_idx}")));
                    }
                }
            }
        }

        guide.ok_or_else(|| RoutingError::NoTrackFound("no guide track".into()))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_guide_edges(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        inverse_routing: bool,
        heading_valid: bool,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<Vec<GuideEdge>> {
        let guide = self.search_guide(
            start_wp,
            end_wp,
            inverse_routing,
            heading_valid,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
            scratch,
        )?;
        guide
            .materialize_edges(&cache.arena)
            .ok_or_else(|| RoutingError::NoTrackFound("missing guide link data".into()))
    }

    #[allow(clippy::too_many_arguments)]
    fn replay_guide_detailed(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        guide_edges: &[GuideEdge],
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        scratch: &mut EngineScratch,
    ) -> Result<Option<OsmTrack>> {
        match model {
            PathModel::Std => self.replay_guide_detailed_typed(
                start_wp,
                end_wp,
                guide_edges,
                ref_track,
                &StdSearchModel,
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.std.buffers,
            ),
            PathModel::Kinematic(params) => self.replay_guide_detailed_typed(
                start_wp,
                end_wp,
                guide_edges,
                ref_track,
                &KinematicSearchModel {
                    params,
                    no_cost: false,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.kin.buffers,
            ),
            PathModel::KinematicNoCost(params) => self.replay_guide_detailed_typed(
                start_wp,
                end_wp,
                guide_edges,
                ref_track,
                &KinematicSearchModel {
                    params,
                    no_cost: true,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                &mut scratch.kin.buffers,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn replay_guide_detailed_typed<M: SearchModel>(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        guide_edges: &[GuideEdge],
        ref_track: Option<&OsmTrack>,
        model: &M,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        buffers: &mut SearchBuffers,
    ) -> Result<Option<OsmTrack>> {
        if guide_edges.is_empty() {
            return Ok(None);
        }
        if !cache.detailed {
            cache.reset_graph();
            cache.detailed = true;
        }
        buffers.prepare_replay();
        let SearchBuffers {
            outgoing,
            transfer_buf,
            pre_transfer_buf,
            pre_paths,
            ..
        } = buffers;

        let timeout_ms = ctx.config.timeout_ms;
        #[cfg(not(target_arch = "wasm32"))]
        let pass_start = Instant::now();
        let clock_start_ms = self.now_ms.as_ref().map(|f| f());

        let start_cp = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
        let end_cp = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
        let start_id1 = start_wp.node1.map_or(0, RawCoord::pack_id);
        let start_id2 = start_wp.node2.map_or(0, RawCoord::pack_id);

        let Some(first_from) = cache.get_start_node(guide_edges[0].from, way_eval)? else {
            return Ok(None);
        };
        let mut cur_state =
            PathState::<M::State>::seed(first_from, cache.arena.node(first_from).selev);
        let mut collector = DetailCollector::new(model.new_detail_accum());
        let mut detours: Vec<Detour> = Vec::new();
        let mut prev_node: Option<NodeId> = None;

        let n_edges = guide_edges.len();
        for (step_idx, edge) in guide_edges.iter().enumerate() {
            if (step_idx & 255) == 0 {
                self.check_cancel_and_timeout(
                    ctx,
                    timeout_ms,
                    #[cfg(not(target_arch = "wasm32"))]
                    pass_start,
                    clock_start_ms,
                )?;
            }

            let cur_node = cur_state.target_node;
            cache.expand_hollow_targets(cur_node, way_eval)?;

            // Match the exact winning edge by `(to_coord, canonical_reverse, desc, geom)` so
            // parallel edges are never confused across the `detailed = true` graph reset.
            let mut matched_lid: Option<LinkId> = None;
            for (lid, link, target, is_rev) in cache.arena.links_of(cur_node) {
                let tn = cache.arena.node(target);
                if tn.coord != edge.to || is_rev != edge.canonical_reverse {
                    continue;
                }
                if cache.arena.link_description(link) == Some(edge.desc.as_slice())
                    && cache.arena.link_geometry(link) == edge.geom.as_deref()
                {
                    matched_lid = Some(lid);
                    break;
                }
            }
            let Some(lid) = matched_lid else {
                return Ok(None);
            };

            pre_paths.clear();
            if step_idx > 0 {
                outgoing.clear();
                outgoing.extend(cache.arena.links_of(cur_node).map(|(l, _, t, is_rev)| {
                    (l, t, directed_link_idx_rev(l, is_rev))
                }));
                let src_prev = prev_node.unwrap_or(cur_node);
                if model.is_kinematic() && cur_state.origin_lon != -1 {
                    compute_kinematic_prepaths(
                        &cache.arena,
                        cur_node,
                        src_prev,
                        cur_state.origin_lon,
                        cur_state.origin_lat,
                        outgoing,
                        ctx.inverse_direction,
                        way_eval,
                        pre_transfer_buf,
                        pre_paths,
                    );
                }

                // Collect off-route voice-hint detours with permissive evaluation (keeping the
                // winning route itself strictly validated below).
                if ctx.config.turn_instruction_mode.code() > 0
                    && let Some(node) = collector.nodes.len().checked_sub(1)
                {
                    for &(out_lid, out_nid, _) in outgoing.iter() {
                        if out_lid == lid || out_nid == src_prev {
                            continue;
                        }
                        let out_node = cache.arena.node(out_nid);
                        if out_node.is_hollow() || !out_node.has_links() {
                            continue;
                        }
                        let out_id64 = out_node.coord.pack_id();
                        // A parallel road that ends at the next junction as well is no detour.
                        if [start_id1, start_id2, edge.to.pack_id()].contains(&out_id64) {
                            continue;
                        }
                        let mut detour_col = collector.detour_from();
                        if advance_link(
                            &cur_state,
                            out_lid,
                            &cache.arena,
                            model,
                            ctx,
                            way_eval,
                            node_eval,
                            ref_track,
                            pre_paths,
                            Some(&mut detour_col),
                            transfer_buf,
                        )
                        .is_some()
                            && let Some(way) = detour_col.first_section_message.take()
                        {
                            detours.push(Detour { node, way });
                        }
                    }
                }
            }

            let is_first = step_idx == 0;
            let is_last = step_idx + 1 == n_edges;
            if is_first {
                let pending = is_last.then_some(SegmentTarget {
                    coord: end_cp,
                    radius: 1.5,
                });
                ctx.set_waypoint(
                    SegmentTarget {
                        coord: start_cp,
                        radius: 1.5,
                    },
                    pending,
                    false,
                );
            } else if is_last {
                ctx.set_waypoint(
                    SegmentTarget {
                        coord: end_cp,
                        radius: 1.5,
                    },
                    None,
                    true,
                );
            }

            let next_opt = advance_link(
                &cur_state,
                lid,
                &cache.arena,
                model,
                ctx,
                way_eval,
                node_eval,
                if is_first { None } else { ref_track },
                pre_paths,
                Some(&mut collector),
                transfer_buf,
            );
            let start_ok = !is_first || ctx.start_matched;
            if is_first || is_last {
                ctx.unset_waypoint();
            }

            let Some(next_state) = next_opt else {
                return Ok(None);
            };
            if !start_ok || (is_last && !next_state.snapped_endpoint()) {
                return Ok(None);
            }
            prev_node = Some(cur_node);
            cur_state = next_state;
        }

        let mut track = OsmTrack::new("brouter");
        track.cost = cur_state.cost;
        track.nodes = collector.nodes;
        track.detours = detours;
        Ok(Some(track))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_astar(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        air_distance_cost_factor: f64,
        cost_cutting_guide: Option<&SearchGuide>,
        ref_track: Option<&OsmTrack>,
        node_limit: Option<usize>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut EngineScratch,
    ) -> Result<AstarOutcome> {
        match model {
            PathModel::Std => self.run_astar_typed(
                start_wp,
                end_wp,
                air_distance_cost_factor,
                cost_cutting_guide,
                ref_track,
                node_limit,
                &StdSearchModel,
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                &mut scratch.std,
            ),
            PathModel::Kinematic(params) => self.run_astar_typed(
                start_wp,
                end_wp,
                air_distance_cost_factor,
                cost_cutting_guide,
                ref_track,
                node_limit,
                &KinematicSearchModel {
                    params,
                    no_cost: false,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                &mut scratch.kin,
            ),
            PathModel::KinematicNoCost(params) => self.run_astar_typed(
                start_wp,
                end_wp,
                air_distance_cost_factor,
                cost_cutting_guide,
                ref_track,
                node_limit,
                &KinematicSearchModel {
                    params,
                    no_cost: true,
                },
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
                &mut scratch.kin,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_astar_typed<M: SearchModel>(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        air_distance_cost_factor: f64,
        cost_cutting_guide: Option<&SearchGuide>,
        ref_track: Option<&OsmTrack>,
        node_limit: Option<usize>,
        model: &M,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
        scratch: &mut SearchScratch<M::State>,
    ) -> Result<AstarOutcome> {
        // Reuse already-woven tiles when `detailed == false` (e.g. pass 1 -> pass 2)
        if cache.detailed {
            cache.reset_graph();
            cache.detailed = false;
        }
        island_pairs.clear_temp_pairs();
        let timeout_ms = ctx.config.timeout_ms;
        #[cfg(not(target_arch = "wasm32"))]
        let pass_start = Instant::now();
        let clock_start_ms = self.now_ms.as_ref().map(|f| f());

        let s1_coord = start_wp.node1.ok_or_else(|| RoutingError::WaypointNotMapped(start_wp.name.clone()))?;
        let s2_coord = start_wp.node2.ok_or_else(|| RoutingError::WaypointNotMapped(start_wp.name.clone()))?;
        let e1_coord = end_wp.node1.ok_or_else(|| RoutingError::WaypointNotMapped(end_wp.name.clone()))?;
        let e2_coord = end_wp.node2.ok_or_else(|| RoutingError::WaypointNotMapped(end_wp.name.clone()))?;
        let end_cp = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
        let start_cp = start_wp.crosspoint.unwrap_or(start_wp.waypoint);

        let start_id1 = s1_coord.pack_id();
        let start_id2 = s2_coord.pack_id();
        let end_id1 = e1_coord.pack_id();
        let end_id2 = e2_coord.pack_id();

        let same_segment = (start_id1 == end_id1 && start_id2 == end_id2)
            || (start_id1 == end_id2 && start_id2 == end_id1);

        let Some(start1) = cache.get_start_node(s1_coord, way_eval)? else {
            return Ok(AstarOutcome::NotFound);
        };
        let Some(start2) = cache.get_start_node(s2_coord, way_eval)? else {
            return Ok(AstarOutcome::NotFound);
        };

        scratch.prepare(node_limit);
        let SearchScratch {
            open_slab,
            next_holder,
            slot_gens,
            free_slots,
            closed_trace,
            open_set,
            link_states,
            buffers,
        } = scratch;
        let SearchBuffers {
            outgoing,
            holder_buf,
            transfer_buf,
            pre_transfer_buf,
            pre_paths,
            section_evals,
        } = buffers;

        // Compute the two initial start paths (start1 -> start2 and start2 -> start1)
        let start_path1 = build_start_path(
            start1,
            start2,
            start_cp,
            end_cp,
            same_segment,
            &cache.arena,
            model,
            ctx,
            way_eval,
            node_eval,
            transfer_buf,
        );
        let start_path2 = build_start_path(
            start2,
            start1,
            start_cp,
            end_cp,
            same_segment,
            &cache.arena,
            model,
            ctx,
            way_eval,
            node_eval,
            transfer_buf,
        );

        let mut next_seq = 0u32;

        // Keep depth-1/0 start seeds isolated from `link_states` so a legal
        // loop (e.g. around a oneway block) can re-enter the starting segment at `depth >= 2`
        // without being closed, drained, or dominated by the partial start seed.
        for sp in [start_path1, start_path2].into_iter().flatten() {
            let f_cost = sp
                .cost
                .saturating_add((f64::from(sp.airdistance) * air_distance_cost_factor) as i32);
            let payload =
                alloc_open_slot(open_slab, next_holder, slot_gens, free_slots, sp, NO_HOLDER);
            let seq = next_seq;
            next_seq = next_seq.wrapping_add(1);
            open_set.push(f_cost, seq, payload);
        }

        let max_total_cost: i32 = cost_cutting_guide
            .map(|cct| cct.cost.saturating_add(100))
            .unwrap_or(1_000_000_000);
        let mut best_splice_est: i32 = max_total_cost;
        let mut match_path: Option<(u32, NodeId, usize)> = None;
        let mut nodes_visited = 0usize;
        let prune_dead_ends = node_limit.is_none() && !self.profile.depends_on_order();

        while let Some(payload) = open_set.pop() {
            if (nodes_visited & 1023) == 0 {
                self.check_cancel_and_timeout(
                    ctx,
                    timeout_ms,
                    #[cfg(not(target_arch = "wasm32"))]
                    pass_start,
                    clock_start_ms,
                )?;
            }
            if let Some(limit) = node_limit
                && nodes_visited >= limit
            {
                return Ok(AstarOutcome::NodeLimitReached);
            }

            let path_idx = payload as u32;
            let payload_gen = (payload >> 32) as u32;
            let entry_idx = path_idx as usize;
            // Stale queue entries (drained holders or freed slots) are rejected from the
            // compact generation array without touching the 60/64-byte `PathState`.
            if slot_gens[entry_idx] != payload_gen {
                continue;
            }
            let (
                cur_link,
                source_node,
                current_node,
                path_cost,
                path_airdist,
                path_depth,
                path_snapped,
                path_entered_dest,
                path_on_dest,
            ) = {
                let p = &open_slab[entry_idx];
                let Some(cl) = p.link_id() else {
                    recycle_open_slot(slot_gens, free_slots, path_idx);
                    continue;
                };
                let sn = cache.arena.link(cl).target(p.target_node);
                (
                    cl,
                    sn,
                    p.target_node,
                    p.cost,
                    p.airdistance,
                    p.tree_depth(),
                    p.snapped_endpoint(),
                    p.did_enter_destination_area(),
                    p.is_on_destination(),
                )
            };

            let d_idx = directed_link_idx(&cache.arena, cur_link, current_node);

            nodes_visited += 1;
            let current_id64 = cache.arena.node(current_node).coord.pack_id();

            if nodes_visited <= MAX_NODES_ISLAND_CHECK && !path_entered_dest {
                let source_id64 = cache.arena.node(source_node).coord.pack_id();
                island_pairs.add_temp_pair(source_id64, current_id64);
            }

            // Check goal arrival (skipping tree_depth == 1 unless same_segment marked depth == 0)
            if path_depth != 1
                && path_snapped
                && (current_id64 == end_id2 || current_id64 == end_id1)
            {
                let source_id64 = cache.arena.node(source_node).coord.pack_id();
                if (source_id64 == end_id1 && current_id64 == end_id2)
                    || (source_id64 == end_id2 && current_id64 == end_id1)
                {
                    let end_trace_idx = closed_trace.len();
                    closed_trace.push(SearchTraceNode {
                        parent: open_slab[entry_idx].parent_idx,
                        link: cur_link,
                        cost: path_cost,
                    });
                    let guide = SearchGuide::from_trace(
                        closed_trace,
                        end_trace_idx,
                        current_node,
                        &cache.arena,
                    );
                    return Ok(AstarOutcome::Found(guide));
                }
            }

            // Collect undominated holders on this directed link and close it (only for depth > 1;
            // depth-1 start seeds remain isolated so loops can re-enter the starting segment).
            holder_buf.clear();
            if path_depth > 1 {
                let mut h = link_states.take_and_close(d_idx);
                while h != NO_HOLDER {
                    holder_buf.push((h, NO_PARENT));
                    h = next_holder[h as usize];
                }
            } else {
                holder_buf.push((path_idx, NO_PARENT));
            }

            // Heuristic splice candidate onto Pass 1 guide (exact directed-link match, excluding
            // partial start/end edges and destination-only zones; does not tighten hard cutoff).
            let mut entry_trace_idx = NO_PARENT;
            if path_depth > 1
                && !path_on_dest
                && let Some(cct) = cost_cutting_guide
                && let Some(&split_idx) = cct.splice_index.get(&d_idx)
            {
                let pe_cost = cct.steps[split_idx].cost;
                let est = path_cost
                    .saturating_add(open_slab[entry_idx].model_state.elevation_correction())
                    .saturating_add(cct.cost.saturating_sub(pe_cost));
                if est <= best_splice_est {
                    let p = &open_slab[entry_idx];
                    entry_trace_idx = closed_trace.len() as u32;
                    closed_trace.push(SearchTraceNode {
                        parent: p.parent_idx,
                        link: cur_link,
                        cost: p.cost,
                    });
                    match_path = Some((entry_trace_idx, current_node, split_idx));
                    best_splice_est = est;
                }
            }

            if path_depth > 1 && !ctx.config.consider_turn_restrictions {
                let rev_idx = d_idx ^ 1;
                link_states.close_if_open(rev_idx);
            }

            if i64::from(path_cost) + i64::from(path_airdist) > i64::from(max_total_cost) + 100 {
                for &(hi, _) in holder_buf.iter() {
                    recycle_open_slot(slot_gens, free_slots, hi);
                }
                continue;
            }

            for (hi, trace_slot) in holder_buf.iter_mut() {
                if *hi == path_idx && entry_trace_idx != NO_PARENT {
                    *trace_slot = entry_trace_idx;
                } else {
                    let p = &open_slab[*hi as usize];
                    let ti = closed_trace.len() as u32;
                    closed_trace.push(SearchTraceNode {
                        parent: p.parent_idx,
                        link: p.link_id().unwrap(),
                        cost: p.cost,
                    });
                    *trace_slot = ti;
                }
            }

            // Ensure all neighbors of `current_node` are non-hollow
            cache.expand_hollow_targets(current_node, way_eval)?;

            // Collect outgoing links into reusable scratch buffer
            outgoing.clear();
            outgoing.extend(cache.arena.links_of(current_node).map(|(lid, _, t, is_rev)| {
                (lid, t, directed_link_idx_rev(lid, is_rev))
            }));

            // Pre-compute PrePaths for kinematic crossing slowdown using the FIRST section's point
            pre_paths.clear();
            let path_origin_lon = open_slab[entry_idx].origin_lon;
            let path_origin_lat = open_slab[entry_idx].origin_lat;
            if model.is_kinematic() && path_origin_lon != -1 {
                compute_kinematic_prepaths(
                    &cache.arena,
                    current_node,
                    source_node,
                    path_origin_lon,
                    path_origin_lat,
                    outgoing,
                    ctx.inverse_direction,
                    way_eval,
                    pre_transfer_buf,
                    pre_paths,
                );
            }

            let enqueue_limit: i64 = i64::from(max_total_cost);

            for &(lid, next_nid, next_d_idx) in outgoing.iter() {
                if next_nid == source_node {
                    continue;
                }
                if link_states.is_closed(next_d_idx) {
                    continue;
                }
                let next_node = cache.arena.node(next_nid);
                if next_node.is_hollow() || !next_node.has_links() {
                    continue;
                }

                let next_id64 = next_node.coord.pack_id();
                let is_final_link = (current_id64 == end_id1 || current_id64 == end_id2)
                    && (next_id64 == end_id1 || next_id64 == end_id2);

                // Dead-end pruning: a non-hollow target node whose every incident link goes back
                // to `current_node` can never produce a successor (U-turns are skipped by
                // `next_nid == source_node`), so evaluating and pushing it is wasted. Final
                // end-waypoint links are exempt because goal arrival is checked on pop; guide
                // splice links are exempt because Pass 2 records splice candidates on pop.
                // Only applied without a node limit after MAX_NODES_ISLAND_CHECK visited nodes so
                // island-check pair accumulation and the `< 500` island decision stay identical
                // (every skipped pop would have counted as one more node above the threshold).
                // Profiles whose results depend on earlier evaluations still evaluate every link.
                if prune_dead_ends
                    && nodes_visited >= MAX_NODES_ISLAND_CHECK
                    && !is_final_link
                    && is_dead_end_target(&cache.arena, current_node, next_nid)
                    && !cost_cutting_guide
                        .is_some_and(|cct| cct.splice_index.contains_key(&next_d_idx))
                {
                    continue;
                }

                // Upstream BRouter approximation: pick the single lowest-cost successor across
                // incoming holders (preserving Java `RoutingEngine` parity).
                let mut best_candidate: Option<PathState<M::State>> = None;

                if holder_buf.len() == 1 {
                    let (hi, hi_trace_idx) = holder_buf[0];
                    if is_final_link {
                        ctx.set_waypoint(
                            SegmentTarget {
                                coord: end_cp,
                                radius: 1.5,
                            },
                            None,
                            true,
                        );
                    }
                    let cand = advance_link(
                        &open_slab[hi as usize],
                        lid,
                        &cache.arena,
                        model,
                        ctx,
                        way_eval,
                        node_eval,
                        ref_track,
                        pre_paths,
                        None,
                        transfer_buf,
                    );
                    if is_final_link {
                        ctx.unset_waypoint();
                    }
                    if let Some(mut c) = cand
                        && (!is_final_link || c.snapped_endpoint())
                        && c.cost >= 0
                    {
                        c.parent_idx = hi_trace_idx;
                        best_candidate = Some(c);
                    }
                } else if !holder_buf.is_empty() {
                    let end_target = is_final_link.then_some(SegmentTarget {
                        coord: end_cp,
                        radius: 1.5,
                    });
                    if let Some(prepared) = PreparedLink::prepare(
                        current_node,
                        lid,
                        &cache.arena,
                        model,
                        ctx,
                        way_eval,
                        node_eval,
                        ref_track,
                        end_target,
                        transfer_buf,
                        section_evals,
                    ) {
                        for &(hi, hi_trace_idx) in holder_buf.iter() {
                            if let Some(mut c) = advance_prepared_link(
                                &prepared,
                                &open_slab[hi as usize],
                                &cache.arena,
                                model,
                                ctx,
                                pre_paths,
                            ) && c.cost >= 0
                                && best_candidate
                                    .as_ref()
                                    .is_none_or(|b| c.cost < b.cost)
                            {
                                c.parent_idx = hi_trace_idx;
                                best_candidate = Some(c);
                            }
                        }
                    }
                }

                if let Some(mut best) = best_candidate {
                    if !is_final_link && i64::from(best.cost) > enqueue_limit + 100 {
                        continue;
                    }

                    // Check domination against existing paths on `next_d_idx`
                    let head = link_states.get(next_d_idx);
                    let mut dominated = false;
                    let mut dom_idx = head;
                    while dom_idx != NO_HOLDER {
                        let dp = &open_slab[dom_idx as usize];
                        if best.definitely_worse_than(dp) {
                            dominated = true;
                            break;
                        }
                        dom_idx = next_holder[dom_idx as usize];
                    }
                    if dominated {
                        continue;
                    }

                    best.airdistance = if is_final_link {
                        0
                    } else {
                        let next_coord = cache.arena.node(next_nid).coord;
                        whole_meters(distance(
                            next_coord.ilon,
                            next_coord.ilat,
                            end_cp.ilon,
                            end_cp.ilat,
                        ))
                    };

                    if !is_final_link
                        && i64::from(best.cost) + i64::from(best.airdistance) > enqueue_limit + 100
                    {
                        continue;
                    }

                    // Keep earlier holders as in the original search. Lower cost alone
                    // does not imply identical kinetic or destination state.
                    let f_cost = best
                        .cost
                        .saturating_add((f64::from(best.airdistance) * air_distance_cost_factor) as i32);
                    let payload = alloc_open_slot(
                        open_slab,
                        next_holder,
                        slot_gens,
                        free_slots,
                        best,
                        head,
                    );
                    link_states.set_head(next_d_idx, payload as u32);
                    let seq = next_seq;
                    next_seq = next_seq.wrapping_add(1);
                    open_set.push(f_cost, seq, payload);
                }
            }

            // Recycle the popped slot and every drained holder on this directed link. Their
            // still-queued entries will see a bumped generation tag and be skipped without
            // touching `open_slab`.
            for &(hi, _) in holder_buf.iter() {
                recycle_open_slot(slot_gens, free_slots, hi);
            }
        }

        // If cost-cutting pruned the suffix, splice best matching prefix onto `cost_cutting_guide`
        if let (Some(cct), Some((mp_idx, mp_node, split_idx))) = (cost_cutting_guide, match_path) {
            let spliced = splice_with_cost_cutting(
                closed_trace,
                mp_idx as usize,
                mp_node,
                split_idx,
                cct,
                &cache.arena,
            );
            return Ok(AstarOutcome::Found(spliced));
        }

        if nodes_visited < MAX_NODES_ISLAND_CHECK && island_pairs.freeze_count() < 5 {
            return Ok(AstarOutcome::Island);
        }

        Ok(AstarOutcome::NotFound)
    }
}

enum AstarOutcome {
    Found(SearchGuide),
    Island,
    NodeLimitReached,
    NotFound,
}

/// Whether the route has to go to this stop. Points with a name of their own are there for a
/// reason, and so are those with a point of interest nearby. Others are called `via1` or `rt1`.
fn is_wanted_stop(stop: &MatchedWaypoint, pois: &[Poi], range: f64) -> bool {
    let at = stop.crosspoint.unwrap_or(stop.waypoint);
    let number = stop.name.strip_prefix("via").or_else(|| stop.name.strip_prefix("rt"));
    stop.wpt_type == WaypointType::Meeting
        || !number.is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
        || pois.iter().any(|poi| {
            distance(poi.coord.ilon, poi.coord.ilat, at.ilon, at.ilat).round() < range
        })
}

/// Index of the last point of the track that has to stay when a later stop is left out: a stop
/// the route has to go to, or the end of a section that was asked for as a straight line.
fn last_wanted_point(stops: &[MatchedWaypoint], pois: &[Poi], range: f64) -> usize {
    (0..stops.len())
        .rev()
        .find(|&i| {
            is_wanted_stop(&stops[i], pois, range)
                || i > 0 && stops[i - 1].wpt_type == WaypointType::Direct
        })
        .map_or(0, |i| stops[i].index_in_track)
}

fn try_freeze_island(island_pairs: &mut NodePairSet, s_wp: &MatchedWaypoint) -> bool {
    if island_pairs.freeze_count() >= 5 {
        return false;
    }
    if !island_pairs.has_temp_pairs()
        && let (Some(n1), Some(n2)) = (s_wp.node1, s_wp.node2)
    {
        let id1 = n1.pack_id();
        let id2 = n2.pack_id();
        if !island_pairs.has_pair(id1, id2) {
            island_pairs.add_temp_pair(id1, id2);
        }
    }
    if !island_pairs.has_temp_pairs() {
        return false;
    }
    island_pairs.freeze_temp_pairs();
    true
}

#[allow(clippy::too_many_arguments)]
fn compute_kinematic_prepaths(
    arena: &GraphArena,
    current_node: NodeId,
    source_node: NodeId,
    origin_lon: i32,
    origin_lat: i32,
    outgoing: &[(LinkId, NodeId, usize)],
    inverse_direction: bool,
    way_eval: &mut WayEvaluator,
    pre_transfer_buf: &mut Vec<TransferNode>,
    pre_paths: &mut Vec<PrePath>,
) {
    let cur_node_ref = arena.node(current_node);
    let cur_coord = cur_node_ref.coord;
    for &(lid, next_nid, _) in outgoing {
        if next_nid == source_node {
            continue;
        }
        let next_node = arena.node(next_nid);
        if next_node.is_hollow() || !next_node.has_links() {
            continue;
        }
        let link = arena.link(lid);
        let is_rev = link.is_reverse(current_node);
        let direction = inverse_direction ^ is_rev;
        let desc_id = link.desc_id();
        let wb = match way_eval.try_evaluate_by_id_cached(direction, arena.generation(), desc_id) {
            Some(wb) => Some(wb),
            None => arena
                .link_description(link)
                .map(|desc| way_eval.evaluate_by_id(direction, arena.generation(), desc_id, desc)),
        };
        if let Some(wb) = wb {
            let first_coord = if let Some(geom) = arena.link_geometry(link) {
                pre_transfer_buf.clear();
                if brouter_mapaccess::decode_geometry(
                    geom,
                    cur_coord,
                    cur_node_ref.selev,
                    next_node.coord,
                    next_node.selev,
                    is_rev,
                    pre_transfer_buf,
                )
                .is_ok()
                    && !pre_transfer_buf.is_empty()
                {
                    pre_transfer_buf[0].coord
                } else {
                    next_node.coord
                }
            } else {
                next_node.coord
            };
            let ang = calc_angle(
                origin_lon,
                origin_lat,
                cur_coord.ilon,
                cur_coord.ilat,
                first_coord.ilon,
                first_coord.ilat,
            );
            pre_paths.push(PrePath {
                angle: ang.angle_deg,
                priority_classifier: wb.priority_classifier as i32,
                classifier_mask: wb.classifier_mask as i32,
            });
        }
    }
}

fn splice_with_cost_cutting(
    trace: &[SearchTraceNode],
    match_idx: usize,
    match_node: NodeId,
    split_idx: usize,
    cct: &SearchGuide,
    arena: &GraphArena,
) -> SearchGuide {
    let pe_cost = cct.steps[split_idx].cost;
    let mut prefix = SearchGuide::from_trace(trace, match_idx, match_node, arena);
    let prefix_cost = prefix.cost;
    for step in &cct.steps[split_idx + 1..] {
        let mut s = *step;
        s.cost = prefix_cost.saturating_add(step.cost.saturating_sub(pe_cost));
        prefix.steps.push(s);
    }
    let total_cost = prefix_cost.saturating_add(cct.cost.saturating_sub(pe_cost));
    SearchGuide::from_steps(prefix.steps, total_cost, arena)
}

#[allow(clippy::too_many_arguments)]
fn build_start_path<M: SearchModel>(
    n1: NodeId,
    n2: NodeId,
    start_cp: RawCoord,
    end_cp: RawCoord,
    same_segment: bool,
    arena: &GraphArena,
    model: &M,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState<M::State>> {
    let seed = PathState::<M::State>::seed(n1, arena.node(n1).selev);
    let mut best_path: Option<PathState<M::State>> = None;
    let mut min_radius = f64::INFINITY;
    let mut best_reached_end = false;

    let pending = same_segment.then_some(SegmentTarget {
        coord: end_cp,
        radius: 1.5,
    });

    for (lid, _, target, _) in arena.links_of(n1) {
        if target != n2 {
            continue;
        }
        let target_node = arena.node(target);
        if target_node.is_hollow() || !target_node.has_links() {
            continue;
        }

        ctx.set_waypoint(
            SegmentTarget {
                coord: start_cp,
                radius: 1.5,
            },
            pending.clone(),
            false,
        );
        let cand = advance_link(
            &seed,
            lid,
            arena,
            model,
            ctx,
            way_eval,
            node_eval,
            None,
            &[],
            None,
            transfer_buf,
        );
        let start_matched = ctx.start_matched;
        let start_radius = ctx.start_match_radius;
        ctx.unset_waypoint();

        if let Some(mut p) = cand
            && start_matched
        {
            let reached_same_seg_end = same_segment && p.snapped_endpoint();
            let tc = target_node.coord;
            p.airdistance = if reached_same_seg_end {
                0
            } else {
                distance(tc.ilon, tc.ilat, end_cp.ilon, end_cp.ilat)
                    .round()
                    .max(1.0) as i32
            };
            p.set_tree_depth(if reached_same_seg_end { 0 } else { 1 });
            let radius_tied = (start_radius - min_radius).abs() <= 1e-9;
            let is_better = best_path.is_none()
                || (reached_same_seg_end && !best_reached_end && start_radius <= min_radius + 1e-9)
                || (reached_same_seg_end == best_reached_end
                    && (start_radius < min_radius - 1e-9
                        || (radius_tied && best_path.as_ref().is_some_and(|b| p.cost < b.cost))))
                || (!best_reached_end && start_radius < min_radius - 1e-9);
            if is_better {
                min_radius = start_radius;
                best_reached_end = reached_same_seg_end;
                best_path = Some(p);
            }
        }
    }

    best_path
}

fn collect_guide_ref_nodes(
    engine: &RoutingEngine,
    ctx: &SearchContext,
    start_wp: &MatchedWaypoint,
    end_wp: &MatchedWaypoint,
    steps: &[SearchStep],
    arena: &GraphArena,
) -> Result<Vec<u64>> {
    #[cfg(not(target_arch = "wasm32"))]
    let pass_start = Instant::now();
    let clock_start_ms = engine.now_ms.as_ref().map(|f| f());
    let n_steps = steps.len();
    let mut out = Vec::with_capacity(n_steps * 2);
    if n_steps == 0 {
        return Ok(out);
    }

    let start_cp = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
    let end_cp = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
    let mut transfer_buf: Vec<TransferNode> = Vec::with_capacity(32);

    for (step_idx, step) in steps.iter().enumerate() {
        if (step_idx & 255) == 0 {
            engine.check_cancel_and_timeout(
                ctx,
                ctx.config.timeout_ms,
                #[cfg(not(target_arch = "wasm32"))]
                pass_start,
                clock_start_ms,
            )?;
        }
        let is_first = step_idx == 0;
        let is_last = step_idx + 1 == n_steps;
        let source_node = arena.node(step.from);
        let target_node = arena.node(step.to);
        let link = arena.link(step.link);
        let is_reverse = link.is_reverse(step.from);

        transfer_buf.clear();
        if let Some(geom) = arena.link_geometry(link)
            && brouter_mapaccess::decode_geometry(
                geom,
                source_node.coord,
                source_node.selev,
                target_node.coord,
                target_node.selev,
                is_reverse,
                &mut transfer_buf,
            )
            .is_err()
        {
            return Err(RoutingError::NoTrackFound("re-tracking failed".into()));
        }

        if !is_first && !is_last {
            for tn in &transfer_buf {
                out.push(tn.coord.pack_id());
            }
            out.push(target_node.coord.pack_id());
            continue;
        }

        // Exact mirror of `advance_link` start/end snap node collection (`model.rs:573-613, 768-856`)
        // so `ref_tracks[leg].node_set` is bit-for-bit identical to `replay_guide_detailed`.
        let mut active_target = Some(SegmentTarget {
            coord: if is_first { start_cp } else { end_cp },
            radius: 1.5,
        });
        let mut pending_endpoint = (is_first && is_last).then_some(SegmentTarget {
            coord: end_cp,
            radius: 1.5,
        });
        let mut is_endpoint = !is_first;
        let mut link_ids = Vec::with_capacity(transfer_buf.len() + 2);
        let mut lon1 = source_node.coord.ilon;
        let mut lat1 = source_node.coord.ilat;
        let n_sections = transfer_buf.len() + 1;
        let mut start_matched = false;
        let mut stopped = false;

        for nsection in 0..n_sections {
            let (lon2, lat2) = if nsection < transfer_buf.len() {
                let tn = transfer_buf[nsection];
                (tn.coord.ilon, tn.coord.ilat)
            } else {
                (target_node.coord.ilon, target_node.coord.ilat)
            };

            let [dlon2m, dlat2m] = lon_lat_to_meter_scales(midpoint(lat1, lat2));
            let seg_geo = SegmentGeo::new(
                RawCoord::new(lon1, lat1),
                RawCoord::new(lon2, lat2),
                dlon2m,
                dlat2m,
            );

            let mut stop_at_endpoint = false;
            let mut end_coord = RawCoord::new(lon1, lat1);

            if let Some(target) = active_target.as_mut()
                && let Some(proj) = seg_geo.project_point(target.coord, target.radius, false)
            {
                target.radius = proj.radius;
                let shortest_coord = proj.point;

                if is_endpoint {
                    stop_at_endpoint = true;
                    end_coord = shortest_coord;
                } else {
                    start_matched = true;
                    link_ids.clear();
                    if proj.way_fraction > 0.0 {
                        link_ids.push(shortest_coord.pack_id());
                    }
                    if let Some(ep) = pending_endpoint.take() {
                        active_target = Some(ep);
                        is_endpoint = true;
                        let [dl2, dlat2] =
                            lon_lat_to_meter_scales(midpoint(shortest_coord.ilat, lat2));
                        let sub_geo = SegmentGeo::new(
                            shortest_coord,
                            RawCoord::new(lon2, lat2),
                            dl2,
                            dlat2,
                        );
                        if let Some(end_target) = active_target.as_mut()
                            && let Some(end_proj) =
                                sub_geo.project_point(end_target.coord, end_target.radius, false)
                        {
                            end_target.radius = end_proj.radius;
                            stop_at_endpoint = true;
                            end_coord = end_proj.point;
                        }
                    }
                }
            }

            if stop_at_endpoint {
                link_ids.push(end_coord.pack_id());
                stopped = true;
                break;
            }
            if nsection + 1 == n_sections {
                break;
            }
            link_ids.push(RawCoord::new(lon2, lat2).pack_id());
            lon1 = lon2;
            lat1 = lat2;
        }

        if (is_first && !start_matched) || (is_last && !stopped) {
            return Err(RoutingError::NoTrackFound("re-tracking failed".into()));
        }
        if !stopped {
            link_ids.push(target_node.coord.pack_id());
        }
        out.extend(link_ids);
    }

    Ok(out)
}

fn build_beeline_segment(
    start_wp: &MatchedWaypoint,
    end_wp: &MatchedWaypoint,
    seg_num: usize,
    model: &PathModel,
    cfg: &RoutingConfig,
) -> OsmTrack {
    let c1 = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
    let c2 = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
    let dist = distance(c1.ilon, c1.ilat, c2.ilon, c2.ilat).round().max(1.0) as i32;
    let (time, energy) = model.time_and_energy_on_flat_ground(cfg, f64::from(dist));

    let msg = MessageData {
        linkdist: dist,
        way_key_values: Some(format!("direct_segment={seg_num}").into()),
        lon: c2.ilon,
        lat: c2.ilat,
        ele: i16::MIN,
        time,
        energy,
        ..Default::default()
    };

    let mut t = OsmTrack::new("beeline");
    t.nodes.push(PathElement::new(c1, i16::MIN, 0, None));
    t.nodes.push(PathElement::new(c2, i16::MIN, 0, Some(msg)));
    t.cost = 0;
    t.build_indices();
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numbered_stops_may_be_left_out() {
        let at = RawCoord::new(188_000_000, 140_000_000);
        let is_wanted = |name: &str| is_wanted_stop(&MatchedWaypoint::new(name, at), &[], 40.0);
        assert!(!["via", "via1", "via12", "rt3"].into_iter().any(is_wanted));
        assert!(["via Roma", "viaduct", "rt_end", "Rome", "from", "to", ""].into_iter().all(is_wanted));
    }

    #[test]
    fn sparse_link_states_reset_cleanly_across_searches() {
        let mut states = LinkStates::new();

        for round in 0u32..4 {
            states.clear();

            for &d in &[0usize, 1, 63, 64, 500, 5000] {
                assert_eq!(states.get(d), NO_HOLDER);
                assert!(!states.is_closed(d));
            }

            states.set_head(5000, round * 10 + 1);
            states.set_head(5000, round * 10 + 2);
            states.set_head(64, round * 10 + 3);
            assert_eq!(states.get(5000), round * 10 + 2);
            assert_eq!(states.take_and_close(64), round * 10 + 3);
            assert!(states.is_closed(64));

            states.close_if_open(0);
            states.close_if_open(63);
            states.close_if_open(5000);
            assert!(states.is_closed(0));
            assert!(states.is_closed(63));
            assert!(states.is_closed(64));
            assert_eq!(states.get(5000), round * 10 + 2);
            assert!(!states.is_closed(65));
        }
    }
}

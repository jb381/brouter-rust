//! 2-pass guided A\* routing engine with alternative routes, roundtrip mode,
//! beeline segments, island detection, and `GetElev`/`GetInfo`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use brouter_expressions::{CompiledProfile, NodeEvaluator, WayEvaluator};
use brouter_mapaccess::{
    GraphArena, LinkId, MatchedWaypoint, NodeId, NodePairSet, NodesCache, SegmentSource,
    TransferNode, WaypointType,
};
use brouter_util::{
    FastBuildHasher, RawCoord, SegmentGeo, calc_angle, destination, distance,
    lon_lat_to_meter_scales,
};

use crate::config::{
    EngineMode, RoutingConfig, RoutingRequest, SearchContext, SegmentTarget,
};
use crate::error::{Result, RoutingError};
use crate::format::{
    export_filename, format_track, format_waypoints_geojson, format_waypoints_gpx,
};
use crate::model::{
    DetailCollector, KinematicSearchModel, NO_PARENT, PathModel, PathState, PrePath, SearchModel,
    SearchModelState, StdSearchModel, advance_link,
};
use crate::track::{MessageData, OsmTrack, PathElement};
use crate::voice_hints::process_voice_hints;

const MAX_NODES_ISLAND_CHECK: usize = 500;
const MAX_DYNAMIC_RANGE: f64 = 60_000.0;

#[derive(Debug, Clone, Copy)]
struct OpenEntry {
    f_cost: i32,
    seq: u32,
    path_idx: u32,
}

const NO_HOLDER: u32 = u32::MAX;

#[inline]
fn directed_link_idx(arena: &GraphArena, lid: LinkId, target: NodeId) -> usize {
    let rev = usize::from(arena.link(lid).n1 == target);
    (lid.0 as usize) * 2 + rev
}

#[derive(Debug)]
struct ClosedBitset {
    words: Vec<u64>,
}

impl ClosedBitset {
    fn with_bits(bits: usize) -> Self {
        Self {
            words: vec![0u64; bits.div_ceil(64)],
        }
    }

    #[inline]
    fn get(&self, idx: usize) -> bool {
        let w = idx >> 6;
        w < self.words.len() && ((self.words[w] >> (idx & 63)) & 1) != 0
    }

    #[inline]
    fn set(&mut self, idx: usize) {
        let w = idx >> 6;
        if w >= self.words.len() {
            self.words.resize((w + 1).next_power_of_two().max(64), 0);
        }
        self.words[w] |= 1u64 << (idx & 63);
    }
}

#[inline]
fn ensure_head_capacity(vec: &mut Vec<u32>, idx: usize) {
    if idx >= vec.len() {
        let grown = vec.len().saturating_add(vec.len() / 2);
        vec.resize((idx + 1).max(grown).max(4096), NO_HOLDER);
    }
}

#[inline]
fn alloc_open_slot<M: SearchModelState>(
    open_slab: &mut Vec<PathState<M>>,
    next_holder: &mut Vec<u32>,
    free_slots: &mut Vec<u32>,
    state: PathState<M>,
    next_h: u32,
) -> u32 {
    if let Some(slot) = free_slots.pop() {
        let idx = slot as usize;
        open_slab[idx] = state;
        next_holder[idx] = next_h;
        slot
    } else {
        let slot = open_slab.len() as u32;
        open_slab.push(state);
        next_holder.push(next_h);
        slot
    }
}

#[inline]
fn recycle_open_slot<M: SearchModelState>(
    open_slab: &mut [PathState<M>],
    free_slots: &mut Vec<u32>,
    slot: u32,
) {
    open_slab[slot as usize].airdistance = -1;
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

impl PartialEq for OpenEntry {
    fn eq(&self, other: &Self) -> bool {
        self.f_cost == other.f_cost && self.seq == other.seq
    }
}
impl Eq for OpenEntry {}

impl PartialOrd for OpenEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OpenEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by f_cost, preserving exact FIFO tie-breaking via monotonic `seq`
        other
            .f_cost
            .cmp(&self.f_cost)
            .then_with(|| other.seq.cmp(&self.seq))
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

/// BRouter core routing engine.
pub struct RoutingEngine {
    source: Arc<dyn SegmentSource>,
    profile: Arc<CompiledProfile>,
    cancel: Arc<AtomicBool>,
    now_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

impl std::fmt::Debug for RoutingEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingEngine")
            .field("source", &self.source)
            .field("profile", &self.profile)
            .field("cancel", &self.cancel)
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
        }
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
                    let [dlon2m, dlat2m] = lon_lat_to_meter_scales((prev_c.ilat + next_c.ilat) >> 1);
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
        timeout_ms: Option<u64>,
        #[cfg(not(target_arch = "wasm32"))] pass_start: Instant,
        clock_start_ms: Option<u64>,
    ) -> Result<()> {
        if self.cancel.load(AtomicOrdering::Relaxed) {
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

    fn do_routing(&self, req: &RoutingRequest) -> Result<RouteOutput> {
        let (track, turn_instruction_mode, alt_target) = self.do_routing_track(req)?;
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
        Ok(RouteOutput {
            track: Some(track),
            formatted,
            mime_type: req.format.mime_type(false),
            file_name,
        })
    }

    fn do_routing_track(
        &self,
        req: &RoutingRequest,
    ) -> Result<(OsmTrack, crate::config::TurnInstructionMode, usize)> {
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
        let mut island_pairs = NodePairSet::new();

        // Outer island-recovery loop (up to 5 freeze cycles matching upstream RoutingEngine)
        let mut final_track: Option<OsmTrack> = None;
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
                );
                ctx.restore_nogo_list();
                if matches!(check_res?, AstarOutcome::Island)
                    && try_freeze_island(&mut island_pairs, s_wp)
                {
                    island_hit = true;
                    break;
                }
            }
            ctx.inverse_direction = false;
            if island_hit {
                continue 'island_retry;
            }

            let n_legs = matched.len() - 1;
            let mut ref_tracks: Vec<Option<OsmTrack>> = vec![None; n_legs];
            let mut retry_for_island = false;

            for alt_idx in 0..=alt_target {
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

                for leg in 0..n_legs {
                    let start_wp = &matched[leg];
                    let end_wp = &matched[leg + 1];
                    let heading_valid = leg == 0 && ctx.start_direction.is_some();

                    let leg_res = if start_wp.wpt_type == WaypointType::Direct {
                        if is_final_alt {
                            Ok(Some(build_beeline_segment(start_wp, end_wp, leg + 1)))
                        } else {
                            continue;
                        }
                    } else if is_final_alt {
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
                        )
                        .map(Some)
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
                        )
                        .map(|node_ids| {
                            let rt = ref_tracks[leg].get_or_insert_with(|| OsmTrack::new("ref"));
                            rt.node_set.extend(node_ids);
                            None
                        })
                    };

                    match leg_res {
                        Ok(Some(seg)) => {
                            let tt = total_track.as_mut().unwrap();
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
                    continue 'island_retry;
                }

                if let Some(mut tt) = total_track {
                    // Interpolate missing bridge/tunnel/beeline elevations before recalc
                    tt.post_elevation_check();

                    // Per-point elevation filter (1-sec LiDAR => 5m, 3-sec SRTM => 10m)
                    tt.recalc_stats_with_filter(|c| {
                        if cache.elevation_type(c.ilon, c.ilat) == 1 {
                            5.0
                        } else {
                            10.0
                        }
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
            break 'island_retry;
        }

        let track = final_track.ok_or_else(|| RoutingError::NoTrackFound("empty result".into()))?;
        Ok((track, cfg.turn_instruction_mode, alt_target))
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
                    )? {
                        return collect_guide_ref_nodes(
                            self,
                            ctx.config.timeout_ms,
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
        )?;
        collect_guide_ref_nodes(
            self,
            ctx.config.timeout_ms,
            start_wp,
            end_wp,
            &guide.steps,
            &cache.arena,
        )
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
    ) -> Result<bool> {
        if steps.is_empty() {
            return Ok(false);
        }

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
        let mut transfer_buf: Vec<TransferNode> = Vec::with_capacity(32);
        let mut pre_transfer_buf: Vec<TransferNode> = Vec::with_capacity(16);
        let mut pre_paths: Vec<PrePath> = Vec::with_capacity(8);
        let mut outgoing: Vec<(LinkId, NodeId)> = Vec::with_capacity(16);
        let mut prev_node: Option<NodeId> = None;

        let n_steps = steps.len();
        for (step_idx, step) in steps.iter().enumerate() {
            if (step_idx & 255) == 0 {
                self.check_cancel_and_timeout(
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
                outgoing.extend(cache.arena.links_of(cur_node).map(|(l, _, t, _)| (l, t)));
                let src_prev = prev_node.unwrap_or(cur_node);
                compute_kinematic_prepaths(
                    &cache.arena,
                    cur_node,
                    src_prev,
                    cur_state.origin_lon,
                    cur_state.origin_lat,
                    &outgoing,
                    ctx.inverse_direction,
                    way_eval,
                    &mut pre_transfer_buf,
                    &mut pre_paths,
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
                &pre_paths,
                None,
                &mut transfer_buf,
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
    ) -> Result<Option<OsmTrack>> {
        if guide_edges.is_empty() {
            return Ok(None);
        }
        if !cache.detailed {
            cache.reset_graph();
            cache.detailed = true;
        }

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
        let mut detours: HashMap<u64, Vec<MessageData>, FastBuildHasher> = HashMap::default();
        let mut transfer_buf: Vec<TransferNode> = Vec::with_capacity(32);
        let mut pre_transfer_buf: Vec<TransferNode> = Vec::with_capacity(16);
        let mut pre_paths: Vec<PrePath> = Vec::with_capacity(8);
        let mut outgoing: Vec<(LinkId, NodeId)> = Vec::with_capacity(16);
        let mut prev_node: Option<NodeId> = None;

        let n_edges = guide_edges.len();
        for (step_idx, edge) in guide_edges.iter().enumerate() {
            if (step_idx & 255) == 0 {
                self.check_cancel_and_timeout(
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
                outgoing.extend(cache.arena.links_of(cur_node).map(|(l, _, t, _)| (l, t)));
                let src_prev = prev_node.unwrap_or(cur_node);
                if model.is_kinematic() && cur_state.origin_lon != -1 {
                    compute_kinematic_prepaths(
                        &cache.arena,
                        cur_node,
                        src_prev,
                        cur_state.origin_lon,
                        cur_state.origin_lat,
                        &outgoing,
                        ctx.inverse_direction,
                        way_eval,
                        &mut pre_transfer_buf,
                        &mut pre_paths,
                    );
                }

                // Collect off-route voice-hint detours with permissive evaluation (keeping the
                // winning route itself strictly validated below).
                if ctx.config.turn_instruction_mode.code() > 0 {
                    let cur_id64 = cache.arena.node(cur_node).coord.pack_id();
                    for &(out_lid, out_nid) in &outgoing {
                        if out_lid == lid || out_nid == src_prev {
                            continue;
                        }
                        let out_node = cache.arena.node(out_nid);
                        if out_node.is_hollow() || !out_node.has_links() {
                            continue;
                        }
                        let out_id64 = out_node.coord.pack_id();
                        if out_id64 == start_id1 || out_id64 == start_id2 {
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
                            &pre_paths,
                            Some(&mut detour_col),
                            &mut transfer_buf,
                        )
                        .is_some()
                            && let Some(msg) = detour_col.first_section_message.take()
                        {
                            detours.entry(cur_id64).or_default().push(msg);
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
                &pre_paths,
                Some(&mut collector),
                &mut transfer_buf,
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
        track.detour_map = detours;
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

        let mut transfer_buf: Vec<TransferNode> = Vec::with_capacity(32);
        let mut pre_transfer_buf: Vec<TransferNode> = Vec::with_capacity(16);
        let mut pre_paths: Vec<PrePath> = Vec::with_capacity(8);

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
            &mut transfer_buf,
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
            &mut transfer_buf,
        );

        let mut open_slab: Vec<PathState<M::State>> = Vec::with_capacity(4096);
        let mut next_holder: Vec<u32> = Vec::with_capacity(4096);
        let mut free_slots: Vec<u32> = Vec::with_capacity(1024);
        let mut closed_trace: Vec<SearchTraceNode> = Vec::with_capacity(4096);
        let mut open_set: BinaryHeap<OpenEntry> = BinaryHeap::with_capacity(4096);
        // Flat O(1) per-directed-link arrays indexed by `directed_link_idx(arena, lid, target)`
        let initial_dirs = (cache.arena.link_count() * 2).max(4096);
        let mut link_head: Vec<u32> = vec![NO_HOLDER; initial_dirs];
        let mut closed_links = ClosedBitset::with_bits(initial_dirs);
        let mut outgoing: Vec<(LinkId, NodeId)> = Vec::with_capacity(16);
        let mut holder_buf: Vec<(u32, u32)> = Vec::with_capacity(8);

        let mut next_seq = 0u32;

        // Keep depth-1/0 start seeds isolated from `link_head` and `closed_links` so a legal
        // loop (e.g. around a oneway block) can re-enter the starting segment at `depth >= 2`
        // without being closed, drained, or dominated by the partial start seed.
        for sp in [start_path1, start_path2].into_iter().flatten() {
            let f_cost = sp
                .cost
                .saturating_add((f64::from(sp.airdistance) * air_distance_cost_factor) as i32);
            let idx = alloc_open_slot(
                &mut open_slab,
                &mut next_holder,
                &mut free_slots,
                sp,
                NO_HOLDER,
            );
            let seq = next_seq;
            next_seq = next_seq.wrapping_add(1);
            open_set.push(OpenEntry {
                f_cost,
                seq,
                path_idx: idx,
            });
        }

        let max_total_cost: i32 = cost_cutting_guide
            .map(|cct| cct.cost.saturating_add(100))
            .unwrap_or(1_000_000_000);
        let mut best_splice_est: i32 = max_total_cost;
        let mut match_path: Option<(u32, NodeId, usize)> = None;
        let mut nodes_visited = 0usize;

        while let Some(entry) = open_set.pop() {
            if (nodes_visited & 1023) == 0 {
                self.check_cancel_and_timeout(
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

            let entry_idx = entry.path_idx as usize;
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
                if p.airdistance == -1 {
                    recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                    continue;
                }
                let Some(cl) = p.link_id() else {
                    recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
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
            if path_depth > 1 && closed_links.get(d_idx) {
                recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                continue;
            }

            nodes_visited += 1;
            let source_id64 = cache.arena.node(source_node).coord.pack_id();
            let current_id64 = cache.arena.node(current_node).coord.pack_id();

            if nodes_visited <= MAX_NODES_ISLAND_CHECK && !path_entered_dest {
                island_pairs.add_temp_pair(source_id64, current_id64);
            }

            // Check goal arrival (skipping tree_depth == 1 unless same_segment marked depth == 0)
            if path_depth != 1
                && ((source_id64 == end_id1 && current_id64 == end_id2)
                    || (source_id64 == end_id2 && current_id64 == end_id1))
                && path_snapped
            {
                let end_trace_idx = closed_trace.len();
                closed_trace.push(SearchTraceNode {
                    parent: open_slab[entry_idx].parent_idx,
                    link: cur_link,
                    cost: path_cost,
                });
                let guide = SearchGuide::from_trace(
                    &closed_trace,
                    end_trace_idx,
                    current_node,
                    &cache.arena,
                );
                return Ok(AstarOutcome::Found(guide));
            }

            // Collect undominated holders on this directed link and close it (only for depth > 1;
            // depth-1 start seeds remain isolated so loops can re-enter the starting segment).
            holder_buf.clear();
            if path_depth > 1 {
                if d_idx < link_head.len() {
                    let mut h = link_head[d_idx];
                    link_head[d_idx] = NO_HOLDER;
                    while h != NO_HOLDER {
                        open_slab[h as usize].airdistance = -1;
                        holder_buf.push((h, NO_PARENT));
                        h = next_holder[h as usize];
                    }
                }
                closed_links.set(d_idx);
            } else {
                open_slab[entry_idx].airdistance = -1;
                holder_buf.push((entry.path_idx, NO_PARENT));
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
                let rev_empty = rev_idx >= link_head.len() || link_head[rev_idx] == NO_HOLDER;
                if rev_empty {
                    closed_links.set(rev_idx);
                }
            }

            if i64::from(path_cost) + i64::from(path_airdist) > i64::from(max_total_cost) + 100 {
                recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                continue;
            }

            for (hi, trace_slot) in &mut holder_buf {
                if *hi == entry.path_idx && entry_trace_idx != NO_PARENT {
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
            outgoing.extend(cache.arena.links_of(current_node).map(|(lid, _, t, _)| (lid, t)));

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
                    &outgoing,
                    ctx.inverse_direction,
                    way_eval,
                    &mut pre_transfer_buf,
                    &mut pre_paths,
                );
            }

            let enqueue_limit: i64 = i64::from(max_total_cost);

            for &(lid, next_nid) in &outgoing {
                if next_nid == source_node {
                    continue;
                }
                let next_node = cache.arena.node(next_nid);
                if next_node.is_hollow() || !next_node.has_links() {
                    continue;
                }

                let next_d_idx = directed_link_idx(&cache.arena, lid, next_nid);
                if closed_links.get(next_d_idx) {
                    continue;
                }

                let next_id64 = next_node.coord.pack_id();
                let is_final_link = (current_id64 == end_id1 || current_id64 == end_id2)
                    && (next_id64 == end_id1 || next_id64 == end_id2);

                // Upstream BRouter approximation: pick the single lowest-cost successor across
                // incoming holders (preserving Java `RoutingEngine` parity).
                let mut best_candidate: Option<PathState<M::State>> = None;

                for &(hi, hi_trace_idx) in &holder_buf {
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
                        &pre_paths,
                        None,
                        &mut transfer_buf,
                    );
                    if is_final_link {
                        ctx.unset_waypoint();
                    }
                    if let Some(mut c) = cand {
                        if is_final_link && !c.snapped_endpoint() {
                            continue;
                        }
                        if c.cost >= 0
                            && best_candidate
                                .as_ref()
                                .is_none_or(|b| c.cost < b.cost)
                        {
                            c.parent_idx = hi_trace_idx;
                            best_candidate = Some(c);
                        }
                    }
                }

                if let Some(mut best) = best_candidate {
                    let next_coord = cache.arena.node(next_nid).coord;
                    best.airdistance = if is_final_link {
                        0
                    } else {
                        distance(next_coord.ilon, next_coord.ilat, end_cp.ilon, end_cp.ilat)
                            .round()
                            .max(1.0) as i32
                    };

                    if !is_final_link
                        && i64::from(best.cost) + i64::from(best.airdistance) > enqueue_limit + 100
                    {
                        continue;
                    }

                    // Check domination against existing paths on `next_d_idx`
                    ensure_head_capacity(&mut link_head, next_d_idx);
                    let mut dominated = false;
                    let mut dom_idx = link_head[next_d_idx];
                    while dom_idx != NO_HOLDER {
                        let dp = &open_slab[dom_idx as usize];
                        if dp.airdistance != -1 && best.definitely_worse_than(dp) {
                            dominated = true;
                            break;
                        }
                        dom_idx = next_holder[dom_idx as usize];
                    }
                    if dominated {
                        continue;
                    }

                    let f_cost = best
                        .cost
                        .saturating_add((f64::from(best.airdistance) * air_distance_cost_factor) as i32);
                    let idx = alloc_open_slot(
                        &mut open_slab,
                        &mut next_holder,
                        &mut free_slots,
                        best,
                        link_head[next_d_idx],
                    );
                    link_head[next_d_idx] = idx;
                    let seq = next_seq;
                    next_seq = next_seq.wrapping_add(1);
                    open_set.push(OpenEntry {
                        f_cost,
                        seq,
                        path_idx: idx,
                    });
                }
            }

            // Recycle the popped slot. Other holders on `d_idx` stay marked `airdistance == -1`
            // and are recycled once their stale `OpenEntry` pops from `open_set` (preventing ABA reuse).
            recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
        }

        // If cost-cutting pruned the suffix, splice best matching prefix onto `cost_cutting_guide`
        if let (Some(cct), Some((mp_idx, mp_node, split_idx))) = (cost_cutting_guide, match_path) {
            let spliced = splice_with_cost_cutting(
                &closed_trace,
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
    outgoing: &[(LinkId, NodeId)],
    inverse_direction: bool,
    way_eval: &mut WayEvaluator,
    pre_transfer_buf: &mut Vec<TransferNode>,
    pre_paths: &mut Vec<PrePath>,
) {
    let cur_node_ref = arena.node(current_node);
    let cur_coord = cur_node_ref.coord;
    for &(lid, next_nid) in outgoing {
        if next_nid == source_node {
            continue;
        }
        let next_node = arena.node(next_nid);
        if next_node.is_hollow() || !next_node.has_links() {
            continue;
        }
        let link = arena.link(lid);
        if let Some(desc) = arena.link_description(link) {
            let is_rev = link.is_reverse(current_node);
            let wb = way_eval.evaluate_by_id(
                inverse_direction ^ is_rev,
                arena.generation(),
                link.desc_id(),
                desc,
            );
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
    timeout_ms: Option<u64>,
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
                timeout_ms,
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

            let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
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
                            lon_lat_to_meter_scales((shortest_coord.ilat + lat2) >> 1);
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

fn build_beeline_segment(start_wp: &MatchedWaypoint, end_wp: &MatchedWaypoint, seg_num: usize) -> OsmTrack {
    let c1 = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
    let c2 = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
    let dist = distance(c1.ilon, c1.ilat, c2.ilon, c2.ilat).round().max(1.0) as i32;

    let msg = MessageData {
        linkdist: dist,
        way_key_values: Some(format!("direct_segment={seg_num}").into()),
        lon: c2.ilon,
        lat: c2.ilat,
        ele: i16::MIN,
        time: 1.0,
        ..Default::default()
    };

    let mut t = OsmTrack::new("beeline");
    t.nodes.push(PathElement::new(c1, i16::MIN, 0, None));
    t.nodes.push(PathElement::new(c2, i16::MIN, 0, Some(msg)));
    t.cost = 0;
    t.build_indices();
    t
}

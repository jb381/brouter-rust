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
use brouter_util::{RawCoord, calc_angle, destination, distance};

use crate::config::{
    EngineMode, RoutingConfig, RoutingRequest, SearchContext, SegmentTarget,
};
use crate::error::{Result, RoutingError};
use crate::format::{
    format_track, format_waypoints_geojson, format_waypoints_gpx,
};
use crate::model::{NO_PARENT, PathModel, PathState, PrePath, TraceNode, advance_link};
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
fn alloc_open_slot(
    open_slab: &mut Vec<PathState>,
    next_holder: &mut Vec<u32>,
    free_slots: &mut Vec<u32>,
    state: PathState,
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
fn recycle_open_slot(open_slab: &mut [PathState], free_slots: &mut Vec<u32>, slot: u32) {
    let p = &mut open_slab[slot as usize];
    p.airdistance = -1;
    p.detail = None;
    free_slots.push(slot);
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

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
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

    fn do_roundtrip(&self, req: &RoutingRequest) -> Result<RouteOutput> {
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

        let way_tags = if include_way_tags {
            // Locate the exact matched edge (n1 -> n2) instead of arbitrarily taking first_link
            let mut matched_desc: Option<&[u8]> = None;
            let mut link_opt = cache.arena.node(n1_id).first_link_id();
            while let Some(lid) = link_opt {
                let link = cache.arena.link(lid);
                if Some(link.target(n1_id)) == n2_id {
                    matched_desc = cache.arena.link_description(link);
                    break;
                }
                link_opt = link.next(n1_id);
            }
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

        // Interpolate elevation along (n1 -> n2) at crosspoint, preserving missing elevation
        let e1 = cache.arena.node(n1_id).selev;
        let selev = match n2_id {
            Some(id2) => {
                let e2 = cache.arena.node(id2).selev;
                let c2 = cache.arena.node(id2).coord;
                match (e1 != i16::MIN, e2 != i16::MIN) {
                    (true, true) => {
                        let d_total = distance(n1_coord.ilon, n1_coord.ilat, c2.ilon, c2.ilat);
                        if d_total > 0.0 {
                            let d_cp = distance(n1_coord.ilon, n1_coord.ilat, cp.ilon, cp.ilat);
                            let frac = (d_cp / d_total).clamp(0.0, 1.0);
                            (f64::from(e1) + (f64::from(e2) - f64::from(e1)) * frac).round() as i16
                        } else {
                            e1
                        }
                    }
                    (true, false) => e1,
                    (false, true) => e2,
                    (false, false) => i16::MIN,
                }
            }
            None => e1,
        };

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

    /// Queries point elevation and matched way tags using an externally owned cancellation flag.
    pub fn point_info_with_cancel(
        mut self,
        coord: RawCoord,
        req: &RoutingRequest,
        cancel: Arc<AtomicBool>,
    ) -> Result<PointInfo> {
        self.cancel = cancel;
        let cfg = RoutingConfig::from_profile(&self.profile, req);
        self.point_info(coord, cfg.waypoint_catching_range)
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

    fn do_routing(&self, req: &RoutingRequest) -> Result<RouteOutput> {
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
                island_pairs.clear_temp_pairs();
                match self.run_astar(
                    s_wp,
                    e_wp,
                    0.0,
                    0.0,
                    None,
                    None,
                    None,
                    Some(MAX_NODES_ISLAND_CHECK),
                    &model,
                    &mut ctx,
                    &mut cache,
                    &mut way_eval,
                    &mut node_eval,
                    &mut island_pairs,
                )? {
                    AstarOutcome::Island => {
                        if island_pairs.freeze_count() < 5 {
                            island_pairs.freeze_temp_pairs();
                            island_hit = true;
                            break;
                        }
                    }
                    AstarOutcome::Found(_) | AstarOutcome::NodeLimitReached | AstarOutcome::NotFound => {}
                }
            }
            ctx.inverse_direction = false;
            if island_hit {
                continue 'island_retry;
            }

            let n_legs = matched.len() - 1;
            let mut ref_tracks: Vec<Option<OsmTrack>> = vec![None; n_legs];
            let mut last_tracks: Vec<Option<OsmTrack>> = vec![None; n_legs];
            let mut retry_for_island = false;

            for alt_idx in 0..=alt_target {
                if self.cancel.load(AtomicOrdering::Relaxed) {
                    return Err(RoutingError::Cancelled);
                }

                let mut total_track = OsmTrack::new(
                    req.track_name
                        .clone()
                        .unwrap_or_else(|| format!("brouter_{}_{alt_idx}", self.profile.name)),
                );

                for leg in 0..n_legs {
                    if let Some(prev_leg) = last_tracks[leg].take() {
                        let rt = ref_tracks[leg].get_or_insert_with(|| OsmTrack::new("ref"));
                        rt.add_nodes_from(&prev_leg);
                    }

                    let start_wp = &matched[leg];
                    let end_wp = &matched[leg + 1];

                    ctx.start_direction_valid = leg == 0 && ctx.start_direction.is_some();

                    let seg = if start_wp.wpt_type == WaypointType::Direct {
                        build_beeline_segment(start_wp, end_wp, leg + 1)
                    } else if cfg.inverse_routing {
                        ctx.inverse_direction = true;
                        let leg_res = self.search_routed_leg(
                            end_wp,
                            start_wp,
                            ref_tracks[leg].as_ref(),
                            &model,
                            &mut ctx,
                            &mut cache,
                            &mut way_eval,
                            &mut node_eval,
                            &mut island_pairs,
                        );
                        ctx.inverse_direction = false;
                        match leg_res {
                            Ok(mut t) => {
                                t.nodes.reverse();
                                t.build_indices();
                                t
                            }
                            Err(RoutingError::NoTrackFound(ref msg)) if msg == "__ISLAND__" => {
                                if island_pairs.freeze_count() < 5 {
                                    island_pairs.freeze_temp_pairs();
                                    retry_for_island = true;
                                    break;
                                }
                                return Err(RoutingError::NoTrackFound("island detected".into()));
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        match self.search_routed_leg(
                            start_wp,
                            end_wp,
                            ref_tracks[leg].as_ref(),
                            &model,
                            &mut ctx,
                            &mut cache,
                            &mut way_eval,
                            &mut node_eval,
                            &mut island_pairs,
                        ) {
                            Ok(t) => t,
                            Err(RoutingError::NoTrackFound(ref msg)) if msg == "__ISLAND__" => {
                                if island_pairs.freeze_count() < 5 {
                                    island_pairs.freeze_temp_pairs();
                                    retry_for_island = true;
                                    break;
                                }
                                return Err(RoutingError::NoTrackFound("island detected".into()));
                            }
                            Err(e) => return Err(e),
                        }
                    };

                    if leg > 0 {
                        matched[leg].index_in_track = total_track.nodes.len().saturating_sub(1);
                    }
                    total_track.append_track(seg.clone());
                    last_tracks[leg] = Some(seg);
                }

                if retry_for_island {
                    continue 'island_retry;
                }

                // Interpolate missing bridge/tunnel/beeline elevations before recalc
                total_track.post_elevation_check();

                // Per-point elevation filter (1-sec LiDAR => 5m, 3-sec SRTM => 10m)
                total_track.recalc_stats_with_filter(|c| {
                    if cache.elevation_type(c.ilon, c.ilat) == 1 {
                        5.0
                    } else {
                        10.0
                    }
                });
                if let Some(last_wp) = matched.last_mut() {
                    last_wp.index_in_track = total_track.nodes.len().saturating_sub(1);
                }
                total_track.matched_waypoints = matched.clone();
                total_track.pois = req.pois.clone();
                total_track.export_waypoints = req.export_waypoints;
                total_track.export_corrected_waypoints = req.export_corrected_waypoints;
                total_track.showspeed = cfg.show_speed;
                total_track.show_speed_profile = cfg.show_speed_profile;
                total_track.show_time = cfg.show_time;

                process_voice_hints(
                    &mut total_track,
                    cfg.turn_instruction_mode,
                    cfg.turn_instruction_roundabouts,
                    cfg.turn_instruction_catching_range,
                    cfg.car_mode,
                    cfg.bike_mode,
                );

                if alt_idx == alt_target {
                    final_track = Some(total_track);
                }
            }
            break 'island_retry;
        }

        let track = final_track.ok_or_else(|| RoutingError::NoTrackFound("empty result".into()))?;
        let formatted = format_track(&track, req.format);
        let file_base = req.track_name.as_deref().unwrap_or("brouter");
        Ok(RouteOutput {
            track: Some(track),
            formatted,
            mime_type: req.format.mime_type(false),
            file_name: format!("{file_base}.{}", req.format.extension()),
        })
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
            && let Some(missing) = matched.iter().find(|m| m.crosspoint.is_none()) {
                return Err(RoutingError::WaypointNotMapped(missing.name.clone()));
            }
        Ok(matched)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
    ) -> Result<OsmTrack> {
        ctx.clean_nogo_list(&[start_wp.waypoint, end_wp.waypoint]);
        let res = self.search_routed_leg_inner(
            start_wp,
            end_wp,
            ref_track,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
        );
        ctx.restore_nogo_list();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn search_routed_leg_inner(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        ref_track: Option<&OsmTrack>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
    ) -> Result<OsmTrack> {
        let mut track: Option<OsmTrack> = None;
        let mut last_air_factor = 0.0f64;
        let coeffs = [ctx.config.pass1_coefficient, ctx.config.pass2_coefficient];

        for (pass_idx, &air_factor) in coeffs.iter().enumerate() {
            if air_factor < 0.0 {
                continue;
            }
            match self.run_astar(
                start_wp,
                end_wp,
                air_factor,
                last_air_factor,
                track.as_ref(),
                ref_track,
                None,
                None,
                model,
                ctx,
                cache,
                way_eval,
                node_eval,
                island_pairs,
            )? {
                AstarOutcome::Found(mut t) => {
                    t.build_indices();
                    track = Some(*t);
                    last_air_factor = air_factor;
                }
                AstarOutcome::Island => {
                    return Err(RoutingError::NoTrackFound("__ISLAND__".into()));
                }
                AstarOutcome::NotFound | AstarOutcome::NodeLimitReached => {
                    return Err(RoutingError::NoTrackFound(format!("pass {pass_idx}")));
                }
            }
        }

        let guide = track.ok_or_else(|| RoutingError::NoTrackFound("no guide track".into()))?;

        // Final detail pass strictly along `guide` to record transfer nodes, kinematics, messages, and detours
        let mut detailed_track = match self.run_astar(
            start_wp,
            end_wp,
            0.0,
            0.0,
            None,
            ref_track,
            Some(&guide),
            None,
            model,
            ctx,
            cache,
            way_eval,
            node_eval,
            island_pairs,
        )? {
            AstarOutcome::Found(t) => *t,
            _ => return Err(RoutingError::NoTrackFound("re-tracking failed".into())),
        };

        detailed_track.build_indices();
        Ok(detailed_track)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_astar(
        &self,
        start_wp: &MatchedWaypoint,
        end_wp: &MatchedWaypoint,
        air_distance_cost_factor: f64,
        last_air_distance_cost_factor: f64,
        cost_cutting_track: Option<&OsmTrack>,
        ref_track: Option<&OsmTrack>,
        guide_track: Option<&OsmTrack>,
        node_limit: Option<usize>,
        model: &PathModel,
        ctx: &mut SearchContext,
        cache: &mut NodesCache,
        way_eval: &mut WayEvaluator,
        node_eval: &mut NodeEvaluator,
        island_pairs: &mut NodePairSet,
    ) -> Result<AstarOutcome> {
        let detail_mode = guide_track.is_some();
        // Reuse already-woven tiles when `detailed` mode matches (e.g. pass 1 -> pass 2)
        if cache.detailed != detail_mode {
            cache.reset_graph();
            cache.detailed = detail_mode;
        }
        island_pairs.clear_temp_pairs();
        let _ = last_air_distance_cost_factor;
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
            detail_mode,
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
            detail_mode,
            &mut transfer_buf,
        );

        let mut open_slab: Vec<PathState> = Vec::with_capacity(4096);
        let mut next_holder: Vec<u32> = Vec::with_capacity(4096);
        let mut free_slots: Vec<u32> = Vec::with_capacity(1024);
        let mut closed_trace: Vec<TraceNode> = Vec::with_capacity(if detail_mode { 64 } else { 4096 });
        let mut open_set: BinaryHeap<OpenEntry> = BinaryHeap::with_capacity(4096);
        // Flat O(1) per-directed-link arrays indexed by `directed_link_idx(arena, lid, target)`
        let initial_dirs = (cache.arena.link_count() * 2).max(4096);
        let mut link_head: Vec<u32> = vec![NO_HOLDER; initial_dirs];
        let mut closed_links = ClosedBitset::with_bits(initial_dirs);
        let mut detours: HashMap<u64, Vec<MessageData>> = HashMap::new();
        let mut outgoing: Vec<(LinkId, NodeId)> = Vec::with_capacity(16);
        let mut holder_buf: Vec<(u32, u32)> = Vec::with_capacity(8);

        let mut next_seq = 0u32;

        for mut sp in [start_path1, start_path2].into_iter().flatten() {
            if !detail_mode {
                sp.parent_idx = if let Some(src_id) = sp.source_node()
                    && cache.arena.node(src_id).coord != cache.arena.node(sp.target_node).coord
                {
                    let root_idx = closed_trace.len() as u32;
                    closed_trace.push(TraceNode {
                        parent: NO_PARENT,
                        target: src_id,
                        cost: 0,
                    });
                    root_idx
                } else {
                    NO_PARENT
                };
            }
            let f_cost = sp
                .cost
                .saturating_add((f64::from(sp.airdistance) * air_distance_cost_factor) as i32);
            let lid = sp.link_id().unwrap();
            let target = sp.target_node;
            let d_idx = directed_link_idx(&cache.arena, lid, target);
            ensure_head_capacity(&mut link_head, d_idx);
            let idx = alloc_open_slot(
                &mut open_slab,
                &mut next_holder,
                &mut free_slots,
                sp,
                link_head[d_idx],
            );
            link_head[d_idx] = idx;
            let seq = next_seq;
            next_seq = next_seq.wrapping_add(1);
            open_set.push(OpenEntry {
                f_cost,
                seq,
                path_idx: idx,
            });
        }

        let mut max_total_cost: i32 = guide_track
            .map(|g| g.cost.saturating_add(5000))
            .or_else(|| cost_cutting_track.map(|cct| cct.cost.saturating_add(100)))
            .unwrap_or(1_000_000_000);
        let mut match_path: Option<(u32, u64, u64)> = None;
        let mut nodes_visited = 0usize;

        while let Some(entry) = open_set.pop() {
            if (nodes_visited & 1023) == 0 {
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
            }
            if let Some(limit) = node_limit
                && nodes_visited >= limit {
                    return Ok(AstarOutcome::NodeLimitReached);
                }

            let entry_idx = entry.path_idx as usize;
            let (cur_link, source_node, current_node, path_cost, path_airdist, path_depth, path_snapped, path_entered_dest) = {
                let p = &open_slab[entry_idx];
                if p.airdistance == -1 {
                    recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                    continue;
                }
                let (Some(cl), Some(sn)) = (p.link_id(), p.source_node()) else {
                    recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                    continue;
                };
                (
                    cl,
                    sn,
                    p.target_node,
                    p.cost,
                    p.airdistance,
                    p.tree_depth,
                    p.snapped_endpoint,
                    p.did_enter_destination_area(),
                )
            };

            let d_idx = directed_link_idx(&cache.arena, cur_link, current_node);
            if closed_links.get(d_idx) {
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
                let mut track = if detail_mode {
                    open_slab[entry_idx].compile_track(&cache.arena, true)
                } else {
                    let end_trace_idx = closed_trace.len();
                    closed_trace.push(TraceNode {
                        parent: open_slab[entry_idx].parent_idx,
                        target: current_node,
                        cost: path_cost,
                    });
                    PathState::compile_track_from_trace(&closed_trace, end_trace_idx, &cache.arena)
                };
                track.detour_map = detours;
                return Ok(AstarOutcome::Found(Box::new(track)));
            }

            // Collect all undominated paths on this directed link and mark it closed.
            // Defer recording compact 12-byte `TraceNode` entries until after the cost cutoff
            // so pruned states never consume `closed_trace` RAM.
            holder_buf.clear();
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

            let mut entry_trace_idx = NO_PARENT;
            if path_depth != 1
                && let Some(cct) = cost_cutting_track
                && let Some(pe_cost) = cct.link_cost(source_id64, current_id64)
            {
                let est = path_cost
                    + open_slab[entry_idx].model_state.elevation_correction()
                    + (cct.cost - pe_cost);
                if est <= max_total_cost {
                    if !detail_mode {
                        let p = &open_slab[entry_idx];
                        entry_trace_idx = closed_trace.len() as u32;
                        closed_trace.push(TraceNode {
                            parent: p.parent_idx,
                            target: p.target_node,
                            cost: p.cost,
                        });
                    }
                    match_path = Some((entry_trace_idx, source_id64, current_id64));
                }
                if est < max_total_cost {
                    max_total_cost = est;
                }
            }

            if path_depth > 1 && !ctx.config.consider_turn_restrictions {
                let rev_idx = d_idx ^ 1;
                let rev_empty = rev_idx >= link_head.len() || link_head[rev_idx] == NO_HOLDER;
                if rev_empty {
                    closed_links.set(rev_idx);
                }
            }

            if i64::from(path_cost) + i64::from(path_airdist)
                > i64::from(max_total_cost) + 100
            {
                for &(hi, _) in &holder_buf {
                    open_slab[hi as usize].detail = None;
                }
                recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
                continue;
            }

            if !detail_mode {
                for (hi, trace_slot) in &mut holder_buf {
                    if *hi == entry.path_idx && entry_trace_idx != NO_PARENT {
                        *trace_slot = entry_trace_idx;
                    } else {
                        let p = &open_slab[*hi as usize];
                        let ti = closed_trace.len() as u32;
                        closed_trace.push(TraceNode {
                            parent: p.parent_idx,
                            target: p.target_node,
                            cost: p.cost,
                        });
                        *trace_slot = ti;
                    }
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
                let cur_node_ref = cache.arena.node(current_node);
                let cur_coord = cur_node_ref.coord;
                for &(lid, next_nid) in &outgoing {
                    if next_nid == source_node {
                        continue;
                    }
                    let next_node = cache.arena.node(next_nid);
                    if next_node.is_hollow() || !next_node.has_links() {
                        continue;
                    }
                    let link = cache.arena.link(lid);
                    if let Some(desc) = cache.arena.link_description(link) {
                        let is_rev = link.is_reverse(current_node);
                        let wb = way_eval.evaluate_by_id(
                            ctx.inverse_direction ^ is_rev,
                            cache.arena.generation(),
                            link.desc_id(),
                            desc,
                        );
                        let first_coord = if let Some(geom) = cache.arena.link_geometry(link) {
                            pre_transfer_buf.clear();
                            if brouter_mapaccess::decode_geometry(
                                geom,
                                cur_coord,
                                cur_node_ref.selev,
                                next_node.coord,
                                next_node.selev,
                                is_rev,
                                &mut pre_transfer_buf,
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
                            path_origin_lon,
                            path_origin_lat,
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

            // `max_total_cost` is monotonically non-increasing and pop-time cutoff rejects
            // `cost + airdistance > max_total_cost + 100`, so pruning at enqueue is exact.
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

                // Guide-track filter in detail mode (recording off-track detours for voice hints)
                if let Some(gt) = guide_track {
                    let gidx = (path_depth as usize) + 1;
                    if gidx >= gt.nodes.len() {
                        continue;
                    }
                    let guide_id = gt.nodes[gidx].coord.pack_id();
                    if next_id64 != guide_id {
                        if ctx.config.turn_instruction_mode.code() > 0
                            && next_id64 != start_id1
                            && next_id64 != start_id2
                            && let Some(mut detour) = advance_link(
                                &open_slab[entry_idx],
                                lid,
                                &cache.arena,
                                model,
                                ctx,
                                way_eval,
                                node_eval,
                                ref_track,
                                &pre_paths,
                                true,
                                &mut transfer_buf,
                            ) {
                                // Use first section message so curved branches report the junction angle
                                if let Some(msg) = detour.take_detour_message() {
                                    detours.entry(current_id64).or_default().push(msg);
                                }
                            }
                        continue;
                    }
                }

                let is_final_link = (current_id64 == end_id1 || current_id64 == end_id2)
                    && (next_id64 == end_id1 || next_id64 == end_id2);

                let mut best_candidate: Option<PathState> = None;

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
                        detail_mode,
                        &mut transfer_buf,
                    );
                    if is_final_link {
                        ctx.unset_waypoint();
                    }
                    if let Some(mut c) = cand {
                        if is_final_link && !c.snapped_endpoint {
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

            // Release detail chains on all closed holders and recycle the popped slot.
            // Other holders on `d_idx` stay marked `airdistance == -1` and are recycled
            // once their stale `OpenEntry` pops from `open_set` (preventing ABA reuse).
            for &(hi, _) in &holder_buf {
                open_slab[hi as usize].detail = None;
            }
            recycle_open_slot(&mut open_slab, &mut free_slots, entry.path_idx);
        }

        // If cost-cutting pruned the suffix, splice best matching prefix onto `cost_cutting_track`
        if let (Some(cct), Some((mp_idx, src_id, cur_id))) = (cost_cutting_track, match_path)
            && let Some(spliced) =
                splice_with_cost_cutting(&closed_trace, mp_idx as usize, src_id, cur_id, cct, &cache.arena)
            {
                return Ok(AstarOutcome::Found(Box::new(spliced)));
            }

        if nodes_visited < MAX_NODES_ISLAND_CHECK && island_pairs.freeze_count() < 5 {
            return Ok(AstarOutcome::Island);
        }

        Ok(AstarOutcome::NotFound)
    }
}

enum AstarOutcome {
    Found(Box<OsmTrack>),
    Island,
    NodeLimitReached,
    NotFound,
}

fn splice_with_cost_cutting(
    trace: &[TraceNode],
    match_idx: usize,
    src_id: u64,
    cur_id: u64,
    cct: &OsmTrack,
    arena: &GraphArena,
) -> Option<OsmTrack> {
    let split_idx = cct.nodes.windows(2).position(|w| {
        w[0].coord.pack_id() == src_id && w[1].coord.pack_id() == cur_id
    })?;
    let pe_cost = cct.nodes[split_idx + 1].cost;
    let mut track = PathState::compile_track_from_trace(trace, match_idx, arena);
    let prefix_cost = track.cost;
    for elem in &cct.nodes[split_idx + 2..] {
        let mut e = elem.clone();
        e.cost = prefix_cost + (elem.cost - pe_cost);
        track.nodes.push(e);
    }
    track.cost = prefix_cost + (cct.cost - pe_cost);
    track.build_indices();
    Some(track)
}

#[allow(clippy::too_many_arguments)]
fn build_start_path(
    n1: NodeId,
    n2: NodeId,
    start_cp: RawCoord,
    end_cp: RawCoord,
    same_segment: bool,
    arena: &GraphArena,
    model: &PathModel,
    ctx: &mut SearchContext,
    way_eval: &mut WayEvaluator,
    node_eval: &mut NodeEvaluator,
    detail_mode: bool,
    transfer_buf: &mut Vec<TransferNode>,
) -> Option<PathState> {
    let seed = PathState::seed(n1, arena.node(n1).selev, model);
    let mut best_path: Option<PathState> = None;
    let mut min_radius = 1e10f64;

    let pending = if same_segment {
        Some(SegmentTarget {
            coord: end_cp,
            radius: 1.5,
        })
    } else {
        None
    };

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
            detail_mode,
            transfer_buf,
        );
        let matched_radius = ctx.active_target.as_ref().map_or(1.5, |t| t.radius);
        let reached_same_seg_end = same_segment && ctx.is_endpoint && matched_radius < 1.5;
        ctx.unset_waypoint();

        if let Some(mut p) = cand {
            let tc = target_node.coord;
            p.airdistance = if reached_same_seg_end {
                0
            } else {
                distance(tc.ilon, tc.ilat, end_cp.ilon, end_cp.ilat)
                    .round()
                    .max(1.0) as i32
            };
            p.tree_depth = if reached_same_seg_end { 0 } else { 1 };
            if matched_radius < min_radius {
                min_radius = matched_radius;
                best_path = Some(p);
            }
        }
    }

    best_path
}

fn build_beeline_segment(start_wp: &MatchedWaypoint, end_wp: &MatchedWaypoint, seg_num: usize) -> OsmTrack {
    let c1 = start_wp.crosspoint.unwrap_or(start_wp.waypoint);
    let c2 = end_wp.crosspoint.unwrap_or(end_wp.waypoint);
    let dist = distance(c1.ilon, c1.ilat, c2.ilon, c2.ilat).round().max(1.0) as i32;

    let msg = MessageData {
        linkdist: dist,
        way_key_values: Some(format!("direct_segment={seg_num}")),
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

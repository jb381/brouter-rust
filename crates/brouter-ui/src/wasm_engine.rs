//! Pure in-browser WebAssembly routing engine powered by `brouter-core` and
//! `MemorySegmentSource`. Designed to run inside the dedicated Web Worker (`brouter-worker`)
//! as well as natively in unit tests and as an inline fallback when Web Workers are unavailable.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use brouter_core::{
    EngineMode, NogoArea, OsmTrack, OutputFormat, Poi, RoutingEngine, RoutingRequest,
    TurnInstructionMode, WaypointInput, format_track,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::source::MemorySegmentReader;
use brouter_mapaccess::{
    MemorySegmentSource, PhysicalFile, SegmentSource, parse_canonical_segment_name,
};
use brouter_util::RawCoord;

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, ProfileSummary, SegmentInfo, WaypointPt,
    extract_missing_segment, route_from_osm_track,
};
use crate::worker_protocol::{ExportPoi, InsertRd5Reply};

const EMBEDDED_LOOKUPS: &str = include_str!("../../../fixtures/profiles2/lookups.dat");
/// Slow phones need more than 15 s per search pass for routes over about 100 km.
const WASM_ROUTE_TIMEOUT_MS: u64 = 60_000;

/// Soft warning threshold (256 MiB) for total `.rd5` bytes retained in 32-bit WASM linear memory.
pub const WARN_WASM_TILES_BYTES: u64 = 256 * 1024 * 1024;
/// Hard cap (512 MiB) to prevent multi-tile browser OOM crashes in 32-bit WASM linear memory.
pub const MAX_WASM_TILES_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum number of compiled `.brf` profiles retained in the bounded LRU cache.
const COMPILED_PROFILE_CACHE_CAPACITY: usize = 16;

/// Built-in profiles in planner order, also available for offline routing.
pub(crate) const EMBEDDED_PROFILES: &[(&str, &str)] = &[
    (
        "tretvieh",
        include_str!("../../../fixtures/profiles2/tretvieh.brf"),
    ),
    (
        "fastbike",
        include_str!("../../../fixtures/profiles2/fastbike.brf"),
    ),
    (
        "gravel",
        include_str!("../../../fixtures/profiles2/gravel.brf"),
    ),
    (
        "vibepacking",
        include_str!("../../../fixtures/profiles2/vibepacking.brf"),
    ),
];

static LOOKUPS_CACHE: OnceLock<Result<Arc<LookupMetadata>, String>> = OnceLock::new();
static FALLBACK_PROFILES_CACHE: OnceLock<Vec<ProfileSummary>> = OnceLock::new();

fn embedded_lookups() -> Result<Arc<LookupMetadata>, String> {
    LOOKUPS_CACHE
        .get_or_init(|| {
            LookupMetadata::parse(EMBEDDED_LOOKUPS)
                .map(Arc::new)
                .map_err(|e| format!("failed parsing embedded lookups.dat: {e}"))
        })
        .clone()
}

/// Returns the embedded `.brf` source for one of the built-in offline profiles, if present.
pub fn embedded_profile_source(name: &str) -> Option<&'static str> {
    EMBEDDED_PROFILES
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, src)| *src)
}

/// Keep the profile controls available when the server catalog is unavailable.
/// Cached once per process/WASM instance so fallback profiles are never recompiled repeatedly.
pub fn offline_fallback_profiles() -> Vec<ProfileSummary> {
    FALLBACK_PROFILES_CACHE
        .get_or_init(|| {
            let Ok(lookups) = embedded_lookups() else {
                return Vec::new();
            };
            let overrides = HashMap::new();
            EMBEDDED_PROFILES
                .iter()
                .filter_map(|&(name, source)| {
                    let profile = CompiledProfile::compile(
                        name,
                        source,
                        Arc::clone(&lookups),
                        &overrides,
                        false,
                    )
                    .ok()?;
                    Some(ProfileSummary {
                        name: name.to_owned(),
                        valid_for_bikes: profile.global_bool("validForBikes", false),
                        valid_for_cars: profile.global_bool("validForCars", false),
                        valid_for_foot: profile.global_bool("validForFoot", false),
                        params: profile.declared_params,
                    })
                })
                .collect()
        })
        .clone()
}

/// Compiles and validates a `.brf` profile locally against embedded `lookups.dat`.
pub fn validate_profile_locally(source: &str) -> Result<(), String> {
    let lookups = embedded_lookups()?;
    CompiledProfile::compile("custom-local", source, lookups, &HashMap::new(), false)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Deterministic 64-bit FNV-1a hash for fast profile cache key pre-filtering.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileCacheKey {
    source_hash: u64,
    source: String,
    overrides: Vec<(String, String)>,
}

impl ProfileCacheKey {
    fn matches(&self, source_hash: u64, source: &str, sorted_overrides: &[(String, String)]) -> bool {
        self.source_hash == source_hash
            && self.overrides == sorted_overrides
            && self.source == source
    }
}

/// Bounded LRU cache of compiled `.brf` profiles keyed by profile source hash + exact source +
/// sorted overrides. Eliminates redundant `.brf` recompilation on waypoint drags and reroutes.
#[derive(Debug)]
struct CompiledProfileLru {
    capacity: usize,
    entries: Vec<(ProfileCacheKey, Arc<CompiledProfile>)>,
    compile_count: u64,
    hit_count: u64,
}

impl Default for CompiledProfileLru {
    fn default() -> Self {
        Self::with_capacity(COMPILED_PROFILE_CACHE_CAPACITY)
    }
}

impl CompiledProfileLru {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: Vec::new(),
            compile_count: 0,
            hit_count: 0,
        }
    }

    fn get_or_compile(
        &mut self,
        source: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, String> {
        let source_hash = fnv1a_64(source.as_bytes());
        let mut sorted_overrides: Vec<(String, String)> = overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sorted_overrides.sort();

        if let Some(pos) = self
            .entries
            .iter()
            .position(|(k, _)| k.matches(source_hash, source, &sorted_overrides))
        {
            self.hit_count = self.hit_count.saturating_add(1);
            let entry = self.entries.remove(pos);
            let profile = Arc::clone(&entry.1);
            self.entries.push(entry);
            return Ok(profile);
        }

        let lookups = embedded_lookups()?;
        let compiled = Arc::new(
            CompiledProfile::compile("wasm-profile", source, lookups, overrides, false)
                .map_err(|e| format!("profile compile error: {e}"))?,
        );
        self.compile_count = self.compile_count.saturating_add(1);

        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        let key = ProfileCacheKey {
            source_hash,
            source: source.to_owned(),
            overrides: sorted_overrides,
        };
        self.entries.push((key, Arc::clone(&compiled)));
        Ok(compiled)
    }
}

/// Lazily formatted export holder for a local WASM route.
/// Retains only `Arc<OsmTrack>` and formats GPX/GeoJSON/KML/CSV strictly on demand.
#[derive(Debug, Clone)]
pub struct LocalExports {
    track: Arc<OsmTrack>,
}

impl LocalExports {
    pub fn new(track: Arc<OsmTrack>) -> Self {
        Self { track }
    }

    /// Returns the number of track nodes used to budget the worker's export LRU cache.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn node_count(&self) -> usize {
        self.track.nodes.len()
    }

    /// Formats the stored track using wire POIs (used by the Web Worker).
    pub fn export_wire(
        &self,
        fmt: OutputFormat,
        pois: &[ExportPoi],
        include_gpx_turns: bool,
    ) -> String {
        if fmt == OutputFormat::Csv {
            return format_track(&self.track, fmt);
        }
        let core_pois: Vec<Poi> = pois
            .iter()
            .map(|p| Poi {
                name: p.name.clone(),
                coord: RawCoord::from_lon_lat(p.lon, p.lat),
                selev: i16::MIN,
            })
            .collect();
        if fmt == OutputFormat::Gpx {
            return brouter_core::format::format_gpx_with_waypoints(
                &self.track,
                &core_pois,
                include_gpx_turns,
            );
        }
        if core_pois.is_empty() {
            return format_track(&self.track, fmt);
        }
        let mut track = (*self.track).clone();
        track.pois = core_pois;
        format_track(&track, fmt)
    }

    /// Formats the stored track using UI [`crate::enrichment::PinnedPoi`] values.
    pub fn export(
        &self,
        fmt: OutputFormat,
        pois: &[crate::enrichment::PinnedPoi],
        include_gpx_turns: bool,
    ) -> String {
        let wire: Vec<ExportPoi> = pois.iter().map(ExportPoi::from).collect();
        self.export_wire(fmt, &wire, include_gpx_turns)
    }
}

/// Complete result of a local in-browser WASM route or roundtrip computation.
#[derive(Debug, Clone)]
pub struct LocalRouteBundle {
    pub route: ComputedRoute,
    pub exports: LocalExports,
    pub loop_waypoints: Option<Vec<WaypointPt>>,
}

/// Outcome of inserting a validated `.rd5` tile into [`WasmRouterStore`].
#[derive(Debug, Clone)]
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub struct InsertRd5Outcome {
    pub info: SegmentInfo,
    pub total_bytes: u64,
    pub memory_warning: Option<String>,
}

/// In-browser store holding user-loaded `.rd5` tiles and a bounded LRU cache of compiled `.brf` profiles.
#[derive(Debug)]
pub struct WasmRouterStore {
    source: MemorySegmentSource,
    compiled_profiles: CompiledProfileLru,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    warn_tile_bytes: u64,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    max_tile_bytes: u64,
}

impl Default for WasmRouterStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmRouterStore {
    pub fn new() -> Self {
        Self {
            source: MemorySegmentSource::new(),
            compiled_profiles: CompiledProfileLru::default(),
            warn_tile_bytes: WARN_WASM_TILES_BYTES,
            max_tile_bytes: MAX_WASM_TILES_BYTES,
        }
    }

    /// Overrides the warning/hard-cap memory thresholds (useful for tests).
    #[cfg(test)]
    fn with_memory_limits(mut self, warn_bytes: u64, max_bytes: u64) -> Self {
        self.warn_tile_bytes = warn_bytes;
        self.max_tile_bytes = max_bytes;
        self
    }

    /// Validates a `.rd5` filename, canonical bounds, and projected memory budget BEFORE copying
    /// bytes from JS into WASM linear memory.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn validate_and_check_budget(
        &self,
        filename: &str,
        incoming_bytes: u64,
    ) -> Result<(String, i32, i32), String> {
        let Some((canonical, lon_min, lat_min)) = parse_canonical_segment_name(filename, true)
        else {
            return Err(format!(
                "invalid or non-canonical .rd5 tile name `{filename}` (expected e.g. E5_N50.rd5)"
            ));
        };

        let existing = self.source.segment_size(&canonical).unwrap_or(0);
        let loaded_bytes = self.source.total_bytes();
        let projected = loaded_bytes
            .saturating_sub(existing)
            .saturating_add(incoming_bytes);
        // During replacement/validation the old tile stays resident while the incoming
        // bytes are copied into WASM linear memory, so budget for that transient peak too.
        let transient_peak = loaded_bytes.saturating_add(incoming_bytes);
        if projected > self.max_tile_bytes || transient_peak > self.max_tile_bytes {
            let incoming_mb = incoming_bytes as f64 / 1_048_576.0;
            let loaded_mb = loaded_bytes as f64 / 1_048_576.0;
            let peak_mb = transient_peak as f64 / 1_048_576.0;
            let limit_mb = self.max_tile_bytes as f64 / 1_048_576.0;
            return Err(format!(
                "Loading `{canonical}.rd5` ({incoming_mb:.1} MB, peak {peak_mb:.1} MB with {loaded_mb:.1} MB currently resident) exceeds the {limit_mb:.0} MB limit for this browser. Remove files you do not need first."
            ));
        }

        Ok((canonical, lon_min, lat_min))
    }

    /// Validates the header, lookup version, and all CRC32 checksums/index bounds of a `.rd5`
    /// tile buffer (without decoding payloads) before inserting or replacing it in browser memory
    /// with zero second byte copy (`Arc<Vec<u8>>`). Micro-tile payloads are decoded and their
    /// CRC32 trailers verified again on first use during routing.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn insert_rd5(&mut self, filename: &str, bytes: Vec<u8>) -> Result<InsertRd5Outcome, String> {
        let size_bytes = bytes.len() as u64;
        let (canonical, lon_min, lat_min) = self.validate_and_check_budget(filename, size_bytes)?;

        // Wrap `Vec<u8>` in `Arc<Vec<u8>>` with ZERO byte copy (only ~40-byte Arc header alloc).
        let arc_bytes = Arc::new(bytes);
        let reader = Arc::new(MemorySegmentReader::new(
            format!("{canonical}.rd5"),
            Arc::clone(&arc_bytes),
        ));
        let lookups = embedded_lookups()?;
        let pf = PhysicalFile::open(reader, Some(lookups.lookup_version))
            .map_err(|e| format!("invalid .rd5 file `{filename}`: {e}"))?;
        pf.check_integrity_fast()
            .map_err(|e| format!("corrupt .rd5 file `{filename}`: {e}"))?;
        drop(pf);

        // Explicitly drop any replaced tile before inserting the validated replacement.
        drop(self.source.remove(&canonical));
        self.source.insert(&canonical, arc_bytes);

        let total_bytes = self.source.total_bytes();
        let memory_warning = (total_bytes > self.warn_tile_bytes).then(|| {
            let mb = total_bytes as f64 / 1_048_576.0;
            format!("{mb:.0} MB is a lot for a browser. Remove files you do not need if routing slows down.")
        });

        Ok(InsertRd5Outcome {
            info: SegmentInfo {
                name: format!("{canonical}.rd5"),
                min_lon: lon_min,
                min_lat: lat_min,
                max_lon: lon_min + 5,
                max_lat: lat_min + 5,
                size_bytes,
            },
            total_bytes,
            memory_warning,
        })
    }

    /// Inserts a validated `.rd5` tile and assembles the full worker/fallback reply snapshot.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn insert_rd5_with_reply(
        &mut self,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<InsertRd5Reply, String> {
        let out = self.insert_rd5(filename, bytes)?;
        Ok(InsertRd5Reply {
            info: out.info,
            total_bytes: out.total_bytes,
            memory_warning: out.memory_warning,
            segments: self.list_segments(),
        })
    }

    /// Removes a single loaded `.rd5` tile by name.
    pub fn remove_segment(&mut self, name: &str) -> bool {
        self.source.remove(name).is_some()
    }

    pub fn clear_segments(&mut self) {
        self.source = MemorySegmentSource::new();
    }

    pub fn total_segment_bytes(&self) -> u64 {
        self.source.total_bytes()
    }

    pub fn list_segments(&self) -> Vec<SegmentInfo> {
        self.source
            .list_segments()
            .into_iter()
            .map(|b| SegmentInfo {
                name: b.name,
                min_lon: b.lon_min,
                min_lat: b.lat_min,
                max_lon: b.lon_max,
                max_lat: b.lat_max,
                size_bytes: b.size_bytes,
            })
            .collect()
    }

    /// Runs BRouter directly inside WebAssembly against loaded in-memory `.rd5` tiles using the
    /// compiled profile LRU cache, direct `OsmTrack -> ComputedRoute` conversion (skipping
    /// GeoJSON formatting/parsing), and lazy export formatting.
    #[allow(clippy::too_many_arguments)]
    pub fn route_local(
        &mut self,
        waypoints: &[WaypointPt],
        nogos: &[NogoCircle],
        nogo_polygons: &[NogoPolygon],
        profile_source: &str,
        overrides: &HashMap<String, String>,
        alternative_idx: u8,
        roundtrip: Option<(f64, f64, usize)>,
    ) -> Result<LocalRouteBundle, String> {
        if self.source.list_segments().is_empty() {
            return Err(
                "No .rd5 files are loaded on this device. Load some or switch to Online.".to_owned(),
            );
        }
        let compiled = self
            .compiled_profiles
            .get_or_compile(profile_source, overrides)?;

        let last_idx = waypoints.len().saturating_sub(1);
        let wp_inputs: Vec<WaypointInput> = waypoints
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let name = if i == 0 {
                    "from".to_owned()
                } else if i == last_idx {
                    "to".to_owned()
                } else {
                    format!("via{i}")
                };
                let mut wp = WaypointInput::from_lon_lat(name, w.lon, w.lat);
                // Align terminal waypoint & roundtrip start handling with HTTP server & MCP
                wp.is_direct = roundtrip.is_none() && i < last_idx && w.direct;
                wp
            })
            .collect();

        let mut req = RoutingRequest::new(wp_inputs);
        req.alternative_idx = alternative_idx.min(3);
        req.timeout_ms = Some(WASM_ROUTE_TIMEOUT_MS);
        let timode = overrides
            .get("turnInstructionMode")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(3);
        req.turn_instruction_mode = Some(TurnInstructionMode::from_code(timode));

        let mut nogo_areas = Vec::with_capacity(nogos.len() + nogo_polygons.len());
        for (i, n) in nogos.iter().enumerate() {
            nogo_areas.push(NogoArea::circle(
                format!("nogo{i}"),
                RawCoord::from_lon_lat(n.lon, n.lat),
                n.radius,
                None,
            ));
        }
        for (i, pg) in nogo_polygons.iter().enumerate() {
            if pg.points.len() >= 3 {
                let coords = pg
                    .points
                    .iter()
                    .map(|&(lon, lat)| RawCoord::from_lon_lat(lon, lat))
                    .collect();
                nogo_areas.push(NogoArea::polygon(format!("poly{i}"), coords, true, None));
            }
        }
        req.nogos = nogo_areas;

        if let Some((radius_km, dir_deg, pts)) = roundtrip {
            req.engine_mode = EngineMode::Roundtrip;
            req.roundtrip_distance_m = Some(radius_km.clamp(0.1, 100.0) * 1000.0);
            req.roundtrip_direction_deg = Some(dir_deg);
            req.roundtrip_points = Some(pts.clamp(3, 12));
        }

        #[cfg(target_arch = "wasm32")]
        let engine = RoutingEngine::new(Arc::new(self.source.clone()), compiled)
            .with_now_ms(Arc::new(|| js_sys::Date::now() as u64));
        #[cfg(not(target_arch = "wasm32"))]
        let engine = RoutingEngine::new(Arc::new(self.source.clone()), compiled);

        let track = engine.route_track(&req).map_err(|e| {
            let err = e.to_string();
            match extract_missing_segment(&err) {
                Some(file) => format!(
                    "This route needs {file}, which is not loaded on this device. Load it or switch to Online."
                ),
                None => err,
            }
        })?;
        let route = route_from_osm_track(&track)?;
        let loop_waypoints = if roundtrip.is_some() && track.matched_waypoints.len() >= 2 {
            Some(
                track
                    .matched_waypoints
                    .iter()
                    .map(|m| {
                        let ll = m.waypoint.to_lon_lat();
                        WaypointPt::new(ll.lon, ll.lat)
                    })
                    .collect(),
            )
        } else {
            None
        };
        let exports = LocalExports::new(Arc::new(track));

        Ok(LocalRouteBundle {
            route,
            exports,
            loop_waypoints,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::parse_route_geojson;
    use brouter_codec::MicroCacheBuilder;
    use brouter_mapaccess::rd5_diff::write_rd5_container;

    /// Builds a valid, CRC32-verified synthetic 5°x5° `E5_N50.rd5` tile with a 3-corridor
    /// parallel network so offline WASM routing, nogos, alternatives, roundtrips, and exports
    /// can be tested with zero external `.rd5` files.
    fn build_synthetic_e5_n50_rd5() -> (Vec<u8>, WaypointPt, WaypointPt, (f64, f64)) {
        let lookups = embedded_lookups().expect("embedded lookups");
        let divisor = 32;
        let cell = 1_000_000 / divisor;
        let lon_deg = 188; // 8°E
        let lat_deg = 140; // 50°N
        let lon_idx = lon_deg * divisor + 23;
        let lat_idx = lat_deg * divisor;
        let base_lon = lon_idx * cell;
        let base_lat = lat_idx * cell;

        let coords = [
            RawCoord::new(base_lon + 500, base_lat + 5000),   // 0: start
            RawCoord::new(base_lon + 2000, base_lat + 5000),  // 1: west hub
            RawCoord::new(base_lon + 6000, base_lat + 7200),  // 2: north branch
            RawCoord::new(base_lon + 6000, base_lat + 5000),  // 3: direct middle branch
            RawCoord::new(base_lon + 6000, base_lat + 2800),  // 4: south branch
            RawCoord::new(base_lon + 10000, base_lat + 5000), // 5: east hub
            RawCoord::new(base_lon + 11500, base_lat + 5000), // 6: destination
        ];

        let mut ld_cw = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "cycleway", &mut ld_cw);
        lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_cw);
        let cw_tags = lookups.way.encode(&ld_cw).unwrap();

        let mut ld_res = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "residential", &mut ld_res);
        lookups.way.add_tag_to_data("surface", "asphalt", &mut ld_res);
        let res_tags = lookups.way.encode(&ld_res).unwrap();

        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        let mut order: Vec<(u32, usize)> = coords
            .iter()
            .enumerate()
            .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
            .collect();
        order.sort_by_key(|&(id, _)| id);

        let elevs = [400i16, 420, 480, 440, 460, 500, 520];
        let edges: &[(usize, usize, &[u8])] = &[
            (0, 1, &cw_tags),
            (1, 2, &res_tags),
            (2, 5, &res_tags),
            (1, 3, &cw_tags),
            (3, 5, &cw_tags),
            (1, 4, &cw_tags),
            (4, 5, &cw_tags),
            (5, 6, &cw_tags),
        ];

        for &(_, orig) in &order {
            let c = coords[orig];
            {
                let w = builder.writer_mut();
                w.write_bool(false);
                w.write_i16(elevs[orig]);
                w.write_var_bytes(None);
                for &(u, v, tags) in edges {
                    if u == orig {
                        let tc = coords[v];
                        let ph = w.write_size_placeholder();
                        w.write_var_i32(tc.ilon - c.ilon);
                        w.write_var_i32(tc.ilat - c.ilat);
                        w.write_mode_and_desc(false, Some(tags));
                        w.inject_size(ph);
                    } else if v == orig {
                        let tc = coords[u];
                        let ph = w.write_size_placeholder();
                        w.write_var_i32(tc.ilon - c.ilon);
                        w.write_var_i32(tc.ilat - c.ilat);
                        w.write_mode_and_desc(true, Some(tags));
                        w.inject_size(ph);
                    }
                }
            }
            builder.finish_node(c.pack_id());
        }

        let encoded = builder.finish().encode().unwrap();
        let tile_idx = ((lon_deg % 5) * 5 + (lat_deg % 5)) as usize;
        let sub_idx = 23usize; // lat_sub = 0, lon_sub = 23
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let mut subs = vec![None; 1024];
        subs[sub_idx] = Some(encoded);
        tiles[tile_idx] = Some(subs);
        let rd5 = write_rd5_container(lookups.lookup_version, 1_700_000_000, 3, &tiles);

        let start = coords[0].to_lon_lat();
        let end = coords[6].to_lon_lat();
        let mid = coords[3].to_lon_lat();
        (
            rd5,
            WaypointPt::new(start.lon, start.lat),
            WaypointPt::new(end.lon, end.lat),
            (mid.lon, mid.lat),
        )
    }

    #[test]
    fn embedded_lookups_and_profiles_compile() {
        let lookups = embedded_lookups().expect("embedded lookups.dat must parse");
        let empty = HashMap::new();
        for &(name, src) in EMBEDDED_PROFILES {
            CompiledProfile::compile(name, src, Arc::clone(&lookups), &empty, false)
                .unwrap_or_else(|e| panic!("embedded profile `{name}` failed to compile: {e}"));
        }
    }

    #[test]
    fn validate_profile_locally_accepts_valid_and_rejects_broken() {
        let tretvieh = embedded_profile_source("tretvieh").expect("tretvieh source");
        assert!(validate_profile_locally(tretvieh).is_ok());
        assert!(validate_profile_locally("---context:way\nassign costfactor = (").is_err());
    }

    #[test]
    fn insert_rd5_validates_filenames_bounds_crc32_replacement_and_budget() {
        let mut store = WasmRouterStore::new();
        assert!(store.insert_rd5("not_a_tile.rd5", vec![0; 64]).is_err());
        assert!(store.insert_rd5("E3_N50.rd5", vec![0; 64]).is_err());
        assert!(store.insert_rd5("E5_N50.rd5", vec![0; 64]).is_err());

        let (mut rd5, _, _, _) = build_synthetic_e5_n50_rd5();
        let rd5_len = rd5.len() as u64;
        let out = store.insert_rd5("E5_N50.rd5", rd5.clone()).expect("valid rd5");
        assert_eq!(out.info.name, "E5_N50.rd5");
        assert_eq!(out.total_bytes, rd5_len);
        assert!(out.memory_warning.is_none());

        let out_upper = store
            .insert_rd5("E5_N50.RD5", rd5.clone())
            .expect("valid uppercase .RD5 replacement");
        assert_eq!(out_upper.info.name, "E5_N50.rd5");
        assert_eq!(out_upper.total_bytes, rd5_len);
        assert_eq!(
            (
                out.info.min_lon,
                out.info.min_lat,
                out.info.max_lon,
                out.info.max_lat
            ),
            (5, 50, 10, 55)
        );
        assert_eq!(store.list_segments().len(), 1);

        // Corrupt a byte inside the encoded micro-cache payload and verify CRC32 integrity rejects it
        // while keeping the previously loaded valid tile intact!
        let mut corrupt = rd5.clone();
        let payload_pos = 200 + 4096 + 4;
        corrupt[payload_pos] ^= 0xff;
        assert!(store.insert_rd5("E5_N50.rd5", corrupt).is_err());
        assert_eq!(store.list_segments().len(), 1);

        // Corrupt the top-level trailer checksum too; structure/checksum validation still rejects it.
        let mut bad_trailer = rd5.clone();
        let trailer_start =
            u64::from_be_bytes(bad_trailer[24 * 8..25 * 8].try_into().unwrap())
                & 0x0000_ffff_ffff_ffff;
        let trailer_crc = trailer_start as usize + 8;
        bad_trailer[trailer_crc] ^= 0xff;
        assert!(store.insert_rd5("E5_N50.rd5", bad_trailer).is_err());
        assert_eq!(store.list_segments().len(), 1);

        // Individual tile removal works
        assert!(store.remove_segment("E5_N50.rd5"));
        assert!(!store.remove_segment("E5_N50.rd5"));
        assert!(store.list_segments().is_empty());

        // Memory budget warning and hard cap (allow room for transient old + new during replacement)
        let mut tight = WasmRouterStore::new().with_memory_limits(rd5_len / 2, rd5_len * 2 + 16);
        let warned = tight.insert_rd5("E5_N50.rd5", rd5.clone()).expect("fits cap");
        assert!(warned.memory_warning.is_some());
        // Replacing the same tile stays within budget because old tile size is subtracted
        let replaced = tight.insert_rd5("E5_N50.rd5", rd5.clone()).expect("replace fits cap");
        assert_eq!(replaced.total_bytes, rd5_len);
        // Adding a second tile exceeding hard cap is rejected before allocation
        assert!(
            tight
                .validate_and_check_budget("E10_N50.rd5", rd5_len + 32)
                .is_err()
        );
        // A replacement whose transient old + new allocation exceeds the cap is rejected too
        let mut peak_cap = WasmRouterStore::new().with_memory_limits(rd5_len / 2, rd5_len + 16);
        peak_cap
            .insert_rd5("E5_N50.rd5", rd5.clone())
            .expect("first tile fits");
        assert!(
            peak_cap
                .insert_rd5("E5_N50.rd5", rd5.clone())
                .is_err()
        );

        // Clear removes all
        rd5.clear();
        tight.clear_segments();
        assert!(tight.list_segments().is_empty());
        assert_eq!(tight.total_segment_bytes(), 0);
    }

    #[test]
    fn compiled_profile_cache_hits_ignores_override_order_and_evicts_lru() {
        let tretvieh = embedded_profile_source("tretvieh").unwrap();
        let fastbike = embedded_profile_source("fastbike").unwrap();
        let gravel = embedded_profile_source("gravel").unwrap();
        let mut cache = CompiledProfileLru::with_capacity(2);

        let mut ov_a = HashMap::new();
        ov_a.insert("turnInstructionMode".into(), "3".into());
        ov_a.insert("avoid_unsafe".into(), "1".into());
        let mut ov_b = HashMap::new();
        ov_b.insert("avoid_unsafe".into(), "1".into());
        ov_b.insert("turnInstructionMode".into(), "3".into());

        let p1 = cache.get_or_compile(tretvieh, &ov_a).unwrap();
        assert_eq!(cache.compile_count, 1);
        assert_eq!(cache.hit_count, 0);

        let p2 = cache.get_or_compile(tretvieh, &ov_b).unwrap();
        assert!(Arc::ptr_eq(&p1, &p2), "identical overrides must hit compiled cache");
        assert_eq!(cache.compile_count, 1);
        assert_eq!(cache.hit_count, 1);

        let p_fast = cache.get_or_compile(fastbike, &HashMap::new()).unwrap();
        assert_eq!(cache.compile_count, 2);

        // Touch tretvieh so fastbike becomes LRU
        let p1_again = cache.get_or_compile(tretvieh, &ov_a).unwrap();
        assert!(Arc::ptr_eq(&p1, &p1_again));

        // Insert gravel -> evicts fastbike (LRU), keeps tretvieh
        let _p_gravel = cache.get_or_compile(gravel, &HashMap::new()).unwrap();
        assert_eq!(cache.compile_count, 3);
        let p1_still_cached = cache.get_or_compile(tretvieh, &ov_a).unwrap();
        assert!(Arc::ptr_eq(&p1, &p1_still_cached));
        assert_eq!(cache.compile_count, 3);

        // fastbike was evicted -> must recompile
        let p_fast2 = cache.get_or_compile(fastbike, &HashMap::new()).unwrap();
        assert!(!Arc::ptr_eq(&p_fast, &p_fast2));
        assert_eq!(cache.compile_count, 4);
    }

    #[test]
    fn gpx_turn_waypoints_are_optional_and_independent_of_pinned_places() {
        use brouter_core::{PathElement, VoiceCmd, VoiceHint, VoiceHintList};

        let coord = RawCoord::from_lon_lat(8.7, 50.0);
        let mut hint = VoiceHint::new(coord, 400, 0, Default::default());
        hint.cmd = VoiceCmd::KeepRight;
        let mut track = OsmTrack::new("Test");
        track.nodes.push(PathElement::new(coord, 400, 0, None));
        track.voice_hints = Some(VoiceHintList {
            turn_instruction_mode: TurnInstructionMode::OsmAndStyle,
            list: vec![hint],
        });
        let exports = LocalExports::new(Arc::new(track));
        let pinned = [crate::enrichment::PinnedPoi {
            id: "node/1".into(),
            name: "Bakery & Café".into(),
            lon: 8.7,
            lat: 50.0,
            category: crate::enrichment::PoiCategory::Bike,
        }];
        let clean = exports.export(OutputFormat::Gpx, &pinned, false);
        assert_eq!(clean.matches("<wpt ").count(), 1);
        assert!(clean.contains("<name>Bakery &amp; Café</name>"));
        assert!(!clean.contains("Keep right"));
        let cues = exports.export(OutputFormat::Gpx, &pinned, true);
        assert_eq!(cues.matches("<wpt ").count(), 2);
        assert!(cues.contains("<name>Keep right</name>"));
        assert_eq!(
            clean.split_once("<trk>").unwrap().1,
            cues.split_once("<trk>").unwrap().1
        );
        assert!(!exports.export(OutputFormat::Gpx, &[], false).contains("<wpt "));
        assert_eq!(
            exports.export(OutputFormat::Gpx, &[], true),
            brouter_core::format_gpx(&exports.track)
        );
    }

    #[test]
    fn direct_osm_track_matches_geojson_round_trip_field_for_field() {
        let (rd5, start, end, _) = build_synthetic_e5_n50_rd5();
        let mut store = WasmRouterStore::new();
        store.insert_rd5("E5_N50.rd5", rd5).unwrap();
        let tretvieh = embedded_profile_source("tretvieh").unwrap();

        let bundle = store
            .route_local(
                &[start.clone(), end.clone()],
                &[],
                &[],
                tretvieh,
                &HashMap::new(),
                0,
                None,
            )
            .expect("local route");

        let geojson = bundle.exports.export(OutputFormat::GeoJson, &[], false);
        let parsed = parse_route_geojson(&geojson).expect("parse formatted geojson");

        assert_eq!(bundle.route.distance_m, parsed.distance_m);
        assert_eq!(bundle.route.filtered_ascend_m, parsed.filtered_ascend_m);
        assert_eq!(bundle.route.total_time_s, parsed.total_time_s);
        assert_eq!(bundle.route.bounds, parsed.bounds);
        assert_eq!(bundle.route.slope_lat_lon, parsed.slope_lat_lon);
        assert_eq!(bundle.route.slope_run_colors, parsed.slope_run_colors);
        assert_eq!(bundle.route.slope_run_counts, parsed.slope_run_counts);
        assert_eq!(bundle.route.points, parsed.points);
        assert_eq!(bundle.route.climbs, parsed.climbs);
        assert_eq!(bundle.route.message_rows, parsed.message_rows);
        assert_eq!(bundle.route.highway_breakdown, parsed.highway_breakdown);
        assert_eq!(bundle.route.surface_breakdown, parsed.surface_breakdown);

        // Re-routing with the same profile hits the compiled profile LRU cache
        let _bundle2 = store
            .route_local(&[end, start], &[], &[], tretvieh, &HashMap::new(), 0, None)
            .expect("cached reroute");
        assert_eq!(store.compiled_profiles.compile_count, 1);
        assert_eq!(store.compiled_profiles.hit_count, 1);
    }

    #[test]
    fn route_local_supports_all_embedded_profiles_nogos_direct_and_exports() {
        let (rd5, start, end, mid) = build_synthetic_e5_n50_rd5();
        let mut store = WasmRouterStore::new();

        // Empty store must return a helpful error
        let tretvieh = embedded_profile_source("tretvieh").unwrap();
        assert!(
            store
                .route_local(
                    &[start.clone(), end.clone()],
                    &[],
                    &[],
                    tretvieh,
                    &HashMap::new(),
                    0,
                    None
                )
                .is_err()
        );

        store.insert_rd5("E5_N50.rd5", rd5).unwrap();

        // Route across all embedded offline profiles and verify lazy exports
        let mut base_dist = 0;
        for &(name, src) in EMBEDDED_PROFILES {
            let bundle = store
                .route_local(
                    &[start.clone(), end.clone()],
                    &[],
                    &[],
                    src,
                    &HashMap::new(),
                    0,
                    None,
                )
                .unwrap_or_else(|e| panic!("offline route failed for `{name}`: {e}"));
            assert!(bundle.route.distance_m > 500, "`{name}` distance too small");
            assert!(bundle.route.points.len() >= 2);
            if name == "tretvieh" {
                base_dist = bundle.route.distance_m;
                assert!(bundle.exports.export(OutputFormat::Gpx, &[], false).contains("<trkpt"));
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::GeoJson, &[], false)
                        .contains("FeatureCollection")
                );
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::Kml, &[], false)
                        .contains("<coordinates>")
                );
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::Csv, &[], false)
                        .contains("Longitude\tLatitude")
                );

                let pinned = vec![crate::enrichment::PinnedPoi {
                    id: "node/99".into(),
                    name: "Bike Repair".into(),
                    lon: mid.0,
                    lat: mid.1,
                    category: crate::enrichment::PoiCategory::Bike,
                }];
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::Gpx, &pinned, false)
                        .contains("<name>Bike Repair</name>")
                );
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::GeoJson, &pinned, false)
                        .contains("Bike Repair")
                );
                assert!(
                    bundle
                        .exports
                        .export(OutputFormat::Kml, &pinned, false)
                        .contains("Bike Repair")
                );
            }
        }

        // Circular no-go over the direct middle corridor forces a longer detour
        let nogo_circle = vec![NogoCircle {
            lon: mid.0,
            lat: mid.1,
            radius: 120.0,
        }];
        let detoured = store
            .route_local(
                &[start.clone(), end.clone()],
                &nogo_circle,
                &[],
                tretvieh,
                &HashMap::new(),
                0,
                None,
            )
            .expect("circle nogo detour");
        assert!(
            detoured.route.distance_m > base_dist,
            "expected circle nogo detour {} > base {}",
            detoured.route.distance_m,
            base_dist
        );

        // Polygon no-go over the middle corridor also forces a detour
        let nogo_poly = vec![NogoPolygon {
            points: vec![
                (mid.0 - 0.001, mid.1 - 0.0008),
                (mid.0 + 0.001, mid.1 - 0.0008),
                (mid.0 + 0.001, mid.1 + 0.0008),
                (mid.0 - 0.001, mid.1 + 0.0008),
            ],
        }];
        let poly_detour = store
            .route_local(
                &[start.clone(), end.clone()],
                &[],
                &nogo_poly,
                tretvieh,
                &HashMap::new(),
                0,
                None,
            )
            .expect("polygon nogo detour");
        assert!(poly_detour.route.distance_m > base_dist);

        // Direct beeline leg has zero routing cost and connects straight across
        let mut direct_start = start.clone();
        direct_start.direct = true;
        let direct_bundle = store
            .route_local(
                &[direct_start, end.clone()],
                &[],
                &[],
                tretvieh,
                &HashMap::new(),
                0,
                None,
            )
            .expect("direct leg route");
        assert!(direct_bundle.route.distance_m > 0);
        let direct_geojson = direct_bundle.exports.export(OutputFormat::GeoJson, &[], false);
        let direct_json: serde_json::Value =
            serde_json::from_str(&direct_geojson).expect("valid direct geojson");
        assert_eq!(direct_json["features"][0]["properties"]["cost"], "0");
        assert!((direct_bundle.route.distance_m - base_dist).abs() <= 5);

        // Custom profile caching + resolution on client
        let client = crate::wasm_client::WasmRouterClient::new();
        client.cache_profile_source("custom_local_1", tretvieh.to_owned());
        assert_eq!(
            client.resolve_profile_source("custom_local_1").as_deref(),
            Some(tretvieh)
        );
        assert!(client.resolve_profile_source("nonexistent").is_none());
    }
}

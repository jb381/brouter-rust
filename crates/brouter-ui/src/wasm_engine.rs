//! Zero-server, in-browser WebAssembly routing engine powered by `brouter-core`
//! and `MemorySegmentSource`. Users can load local `.rd5` tiles from More → Offline maps & data
//! and route 100% offline inside the browser.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use brouter_core::{
    EngineMode, NogoArea, OsmTrack, OutputFormat, Poi, RoutingEngine, RoutingRequest,
    TurnInstructionMode, WaypointInput, format_track,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::source::MemorySegmentReader;
use brouter_mapaccess::{
    MemorySegmentSource, PhysicalFile, SegmentSource, parse_segment_name, segment_base_name,
};
use brouter_util::RawCoord;

use leptos::prelude::{GetUntracked, LocalStorage, Set, StoredValue, UpdateValue, WithValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, ProfileSummary, SegmentInfo, WaypointPt,
    fetch_profile_source, parse_route_geojson,
};
use crate::state::{EngineBackend, UiState};

const EMBEDDED_LOOKUPS: &str = include_str!("../../../fixtures/profiles2/lookups.dat");
const WASM_ROUTE_TIMEOUT_MS: u64 = 15_000;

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
pub fn offline_fallback_profiles() -> Vec<ProfileSummary> {
    let Ok(lookups) = embedded_lookups() else {
        return Vec::new();
    };
    let overrides = HashMap::new();
    EMBEDDED_PROFILES
        .iter()
        .filter_map(|&(name, source)| {
            let profile =
                CompiledProfile::compile(name, source, Arc::clone(&lookups), &overrides, false)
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
}

/// Compiles and validates a `.brf` profile locally against embedded `lookups.dat`.
pub fn validate_profile_locally(source: &str) -> Result<(), String> {
    let lookups = embedded_lookups()?;
    CompiledProfile::compile("custom-local", source, lookups, &HashMap::new(), false)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Lazily formatted export holder for a local WASM route (avoids upfront GPX/KML/CSV formatting).
#[derive(Debug, Clone)]
pub struct LocalExports {
    track: Arc<OsmTrack>,
    geojson: String,
}

impl LocalExports {
    pub fn export(
        &self,
        fmt: OutputFormat,
        pois: &[crate::enrichment::PinnedPoi],
        include_gpx_turns: bool,
    ) -> String {
        if fmt == OutputFormat::Csv {
            return format_track(&self.track, fmt);
        }
        if fmt == OutputFormat::GeoJson && pois.is_empty() {
            return self.geojson.clone();
        }
        let pois: Vec<Poi> = pois
            .iter()
            .map(|p| Poi {
                name: p.sanitized_wire_name(),
                coord: RawCoord::from_lon_lat(p.lon, p.lat),
                selev: i16::MIN,
            })
            .collect();
        if fmt == OutputFormat::Gpx {
            return brouter_core::format::format_gpx_with_waypoints(&self.track, &pois, include_gpx_turns);
        }
        if pois.is_empty() {
            return format_track(&self.track, fmt);
        }
        let mut track = (*self.track).clone();
        track.pois = pois;
        format_track(&track, fmt)
    }
}

/// Resolves a profile's `.brf` source from the local WASM cache or embedded built-ins,
/// falling back to fetching and caching it from the server.
pub async fn resolve_or_fetch_profile_source(
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
    prof: &str,
) -> Result<String, String> {
    if let Some(cached) = wasm_store.with_value(|s| s.resolve_profile_source(prof)) {
        return Ok(cached);
    }
    match fetch_profile_source(prof).await {
        Ok(src) => {
            wasm_store.update_value(|s| s.cache_profile_source(prof.to_owned(), src.clone()));
            Ok(src)
        }
        Err(e) => Err(format!(
            "Profile `{prof}` is not embedded for offline WASM mode and could not be fetched ({e}). Switch to one of the built-in profiles in the planner."
        )),
    }
}

/// Converts a browser `FileList` into a `Vec<web_sys::File>`.
pub fn file_list_to_vec(files: &web_sys::FileList) -> Vec<web_sys::File> {
    (0..files.length()).filter_map(|i| files.get(i)).collect()
}

/// Reads and validates `.rd5` files into browser WASM memory, updating `local_segments`
/// and auto-switching to `EngineBackend::LocalWasm` unless the user manually toggled backend.
pub fn load_rd5_files_into_wasm(
    rd5_files: Vec<web_sys::File>,
    state: UiState,
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
    status_out: Option<leptos::prelude::RwSignal<Option<String>>>,
) {
    if rd5_files.is_empty() {
        return;
    }
    let upload_gen = state.wasm_upload_gen.get_untracked();
    let backend_gen = state.backend_user_gen.get_untracked();
    if let Some(sig) = status_out {
        sig.try_set(Some(format!("Loading {} .rd5 file(s)...", rd5_files.len())));
    }
    spawn_local(async move {
        let mut loaded = 0usize;
        let mut last_err = None;
        for file in rd5_files {
            let name = file.name();
            match JsFuture::from(file.array_buffer()).await {
                Ok(buf) => {
                    if state.wasm_upload_gen.get_untracked() != upload_gen {
                        return;
                    }
                    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                    let mut res = Err(String::new());
                    wasm_store.update_value(|store| {
                        res = store.insert_rd5(&name, bytes);
                    });
                    match res {
                        Ok(_) => loaded += 1,
                        Err(e) => {
                            if status_out.is_none() {
                                state.error.set(Some(e.clone()));
                            }
                            last_err = Some(e);
                        }
                    }
                }
                Err(_) => {
                    let msg = format!("Could not read .rd5 file {name}");
                    if status_out.is_none() {
                        state.error.set(Some(msg.clone()));
                    }
                    last_err = Some(msg);
                }
            }
        }
        if state.wasm_upload_gen.get_untracked() != upload_gen {
            return;
        }
        if loaded > 0 || status_out.is_some() {
            let segs = wasm_store.with_value(|s| s.list_segments());
            state.local_segments.set(segs);
            if loaded > 0
                && state.backend_user_gen.get_untracked() == backend_gen
            {
                state.engine_backend.set(EngineBackend::LocalWasm);
            }
            if status_out.is_none() && loaded > 0 && last_err.is_none() {
                state.error.set(None);
            }
        }
        if let Some(sig) = status_out {
            sig.try_set(Some(match last_err {
                Some(err) => format!("Loaded {loaded}; error: {err}"),
                None => format!("Loaded {loaded} .rd5 tile(s) into browser WASM memory."),
            }));
        }
    });
}

/// Complete result of a local in-browser WASM route or roundtrip computation.
#[derive(Debug, Clone)]
pub struct LocalRouteBundle {
    pub route: ComputedRoute,
    pub exports: LocalExports,
    pub loop_waypoints: Option<Vec<WaypointPt>>,
}

/// In-browser store holding user-loaded `.rd5` tiles and cached `.brf` profile sources.
#[derive(Debug, Default)]
pub struct WasmRouterStore {
    source: MemorySegmentSource,
    profile_sources: HashMap<String, String>,
}

impl WasmRouterStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Caches a fetched or explicitly applied `.brf` profile source for offline reuse.
    pub fn cache_profile_source(&mut self, name: impl Into<String>, source: String) {
        self.profile_sources.insert(name.into(), source);
    }

    /// Resolves a profile source from the in-memory cache or embedded built-in profiles.
    pub fn resolve_profile_source(&self, name: &str) -> Option<String> {
        self.profile_sources
            .get(name)
            .cloned()
            .or_else(|| embedded_profile_source(name).map(ToOwned::to_owned))
    }

    /// Validates header, lookup version, AND full CRC32 integrity of a `.rd5` tile buffer before
    /// inserting or replacing it in browser memory.
    pub fn insert_rd5(&mut self, filename: &str, bytes: Vec<u8>) -> Result<SegmentInfo, String> {
        let trimmed = filename.trim();
        let base = if trimmed.len() > 4
            && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b".rd5")
        {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        };
        let Some((lon_min, lat_min)) = parse_segment_name(base) else {
            return Err(format!(
                "invalid .rd5 tile name `{filename}` (expected e.g. E5_N50.rd5)"
            ));
        };
        if lon_min.rem_euclid(5) != 0
            || lat_min.rem_euclid(5) != 0
            || !(-180..180).contains(&lon_min)
            || !(-90..90).contains(&lat_min)
        {
            return Err(format!("non-canonical .rd5 tile bounds in `{filename}`"));
        }
        let canonical = segment_base_name(lon_min + 180, lat_min + 90);
        if canonical != base {
            return Err(format!(
                "non-canonical tile name `{filename}` (expected `{canonical}.rd5`)"
            ));
        }

        let arc_bytes: Arc<[u8]> = Arc::from(bytes);
        let reader = Arc::new(MemorySegmentReader::new(
            format!("{canonical}.rd5"),
            Arc::clone(&arc_bytes),
        ));
        let lookups = embedded_lookups()?;
        let pf = PhysicalFile::open(reader, Some(lookups.lookup_version))
            .map_err(|e| format!("invalid .rd5 file `{filename}`: {e}"))?;
        pf.check_integrity()
            .map_err(|e| format!("corrupt .rd5 file `{filename}`: {e}"))?;

        let size_bytes = arc_bytes.len() as u64;
        self.source.insert(&canonical, arc_bytes);

        Ok(SegmentInfo {
            name: format!("{canonical}.rd5"),
            min_lon: lon_min,
            min_lat: lat_min,
            max_lon: lon_min + 5,
            max_lat: lat_min + 5,
            size_bytes,
        })
    }

    pub fn clear_segments(&mut self) {
        self.source = MemorySegmentSource::new();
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

    /// Runs BRouter directly inside WebAssembly against loaded in-memory `.rd5` tiles with a
    /// bounded wall-clock timeout and lazy export formatting.
    #[allow(clippy::too_many_arguments)]
    pub fn route_local(
        &self,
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
                "No local .rd5 tiles loaded. Open More → Offline maps & data to load a tile."
                    .to_owned(),
            );
        }
        let lookups = embedded_lookups()?;
        let compiled = Arc::new(
            CompiledProfile::compile("wasm-profile", profile_source, lookups, overrides, false)
                .map_err(|e| format!("profile compile error: {e}"))?,
        );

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
        req.format = OutputFormat::GeoJson;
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

        let output = engine.route(&req).map_err(|e| e.to_string())?;
        let track = output
            .track
            .ok_or_else(|| "WASM routing engine returned no track".to_owned())?;

        let route = parse_route_geojson(&output.formatted)?;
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
        let exports = LocalExports {
            track: Arc::new(track),
            geojson: output.formatted,
        };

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
    fn insert_rd5_validates_filenames_bounds_and_crc32() {
        let mut store = WasmRouterStore::new();
        assert!(store.insert_rd5("not_a_tile.rd5", vec![0; 64]).is_err());
        assert!(store.insert_rd5("E3_N50.rd5", vec![0; 64]).is_err());
        assert!(store.insert_rd5("E5_N50.rd5", vec![0; 64]).is_err());

        let (mut rd5, _, _, _) = build_synthetic_e5_n50_rd5();
        let info = store.insert_rd5("E5_N50.rd5", rd5.clone()).expect("valid rd5");
        assert_eq!(info.name, "E5_N50.rd5");
        let info_upper = store.insert_rd5("E5_N50.RD5", rd5.clone()).expect("valid uppercase .RD5");
        assert_eq!(info_upper.name, "E5_N50.rd5");
        assert_eq!((info.min_lon, info.min_lat, info.max_lon, info.max_lat), (5, 50, 10, 55));
        assert_eq!(store.list_segments().len(), 1);

        // Corrupt a byte inside the encoded micro-cache payload and verify CRC32 integrity rejects it
        let payload_pos = 200 + 4096 + 4;
        rd5[payload_pos] ^= 0xff;
        assert!(store.insert_rd5("E5_N50.rd5", rd5).is_err());

        store.clear_segments();
        assert!(store.list_segments().is_empty());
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
            transport_mode: 1,
            list: vec![hint],
        });
        let exports = LocalExports {
            track: Arc::new(track),
            geojson: String::new(),
        };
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
        assert_eq!(clean.split_once("<trk>").unwrap().1, cues.split_once("<trk>").unwrap().1);
        assert!(!exports.export(OutputFormat::Gpx, &[], false).contains("<wpt "));
        assert_eq!(exports.export(OutputFormat::Gpx, &[], true), brouter_core::format_gpx(&exports.track));
    }

    #[test]
    fn route_local_supports_all_embedded_profiles_nogos_direct_and_exports() {
        let (rd5, start, end, mid) = build_synthetic_e5_n50_rd5();
        let mut store = WasmRouterStore::new();

        // Empty store must return a helpful error
        let tretvieh = embedded_profile_source("tretvieh").unwrap();
        assert!(
            store
                .route_local(&[start.clone(), end.clone()], &[], &[], tretvieh, &HashMap::new(), 0, None)
                .is_err()
        );

        store.insert_rd5("E5_N50.rd5", rd5).unwrap();

        // Route across all embedded offline profiles and verify lazy exports
        let mut base_dist = 0;
        for &(name, src) in EMBEDDED_PROFILES {
            let bundle = store
                .route_local(&[start.clone(), end.clone()], &[], &[], src, &HashMap::new(), 0, None)
                .unwrap_or_else(|e| panic!("offline route failed for `{name}`: {e}"));
            assert!(bundle.route.distance_m > 500, "`{name}` distance too small");
            assert!(bundle.route.points.len() >= 2);
            if name == "tretvieh" {
                base_dist = bundle.route.distance_m;
                assert!(bundle.exports.export(OutputFormat::Gpx, &[], false).contains("<trkpt"));
                assert!(bundle.exports.export(OutputFormat::GeoJson, &[], false).contains("FeatureCollection"));
                assert!(bundle.exports.export(OutputFormat::Kml, &[], false).contains("<coordinates>"));
                assert!(bundle.exports.export(OutputFormat::Csv, &[], false).contains("Longitude\tLatitude"));

                let pinned = vec![crate::enrichment::PinnedPoi {
                    id: "node/99".into(),
                    name: "Bike Repair".into(),
                    lon: mid.0,
                    lat: mid.1,
                    category: crate::enrichment::PoiCategory::Bike,
                }];
                assert!(bundle.exports.export(OutputFormat::Gpx, &pinned, false).contains("<name>Bike Repair</name>"));
                assert!(bundle.exports.export(OutputFormat::GeoJson, &pinned, false).contains("Bike Repair"));
                assert!(bundle.exports.export(OutputFormat::Kml, &pinned, false).contains("Bike Repair"));
            }
        }

        // Circular no-go over the direct middle corridor forces a longer detour
        let nogo_circle = vec![NogoCircle {
            lon: mid.0,
            lat: mid.1,
            radius: 120.0,
        }];
        let detoured = store
            .route_local(&[start.clone(), end.clone()], &nogo_circle, &[], tretvieh, &HashMap::new(), 0, None)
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
            .route_local(&[start.clone(), end.clone()], &[], &nogo_poly, tretvieh, &HashMap::new(), 0, None)
            .expect("polygon nogo detour");
        assert!(poly_detour.route.distance_m > base_dist);

        // Direct beeline leg has zero routing cost and connects straight across
        let mut direct_start = start.clone();
        direct_start.direct = true;
        let direct_bundle = store
            .route_local(&[direct_start, end.clone()], &[], &[], tretvieh, &HashMap::new(), 0, None)
            .expect("direct leg route");
        assert!(direct_bundle.route.distance_m > 0);
        let direct_json: serde_json::Value =
            serde_json::from_str(&direct_bundle.exports.geojson).expect("valid direct geojson");
        assert_eq!(direct_json["features"][0]["properties"]["cost"], "0");
        assert!((direct_bundle.route.distance_m - base_dist).abs() <= 5);

        // Custom profile caching + resolution
        store.cache_profile_source("custom_local_1", tretvieh.to_owned());
        assert_eq!(store.resolve_profile_source("custom_local_1").as_deref(), Some(tretvieh));
        assert!(store.resolve_profile_source("nonexistent").is_none());
    }
}

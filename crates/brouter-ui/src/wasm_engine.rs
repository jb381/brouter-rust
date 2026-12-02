//! Zero-server, in-browser WebAssembly routing engine powered by `brouter-core`
//! and `MemorySegmentSource`. Users can drop local `.rd5` tiles in the Data tab
//! and route 100% offline inside the browser.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use brouter_core::{
    EngineMode, NogoArea, OsmTrack, OutputFormat, RoutingEngine, RoutingRequest,
    TurnInstructionMode, WaypointInput, format_track,
};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::source::MemorySegmentReader;
use brouter_mapaccess::{
    MemorySegmentSource, PhysicalFile, SegmentSource, parse_segment_name, segment_base_name,
};
use brouter_util::RawCoord;

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, SegmentInfo, WaypointPt, parse_route_geojson,
};

const EMBEDDED_LOOKUPS: &str = include_str!("../../../fixtures/profiles2/lookups.dat");
const WASM_ROUTE_TIMEOUT_MS: u64 = 15_000;

/// Built-in profiles embedded for zero-server offline WASM routing.
const EMBEDDED_PROFILES: &[(&str, &str)] = &[
    (
        "trekking",
        include_str!("../../../fixtures/profiles2/trekking.brf"),
    ),
    (
        "fastbike",
        include_str!("../../../fixtures/profiles2/fastbike.brf"),
    ),
    (
        "gravel",
        include_str!("../../../fixtures/profiles2/gravel.brf"),
    ),
    ("mtb", include_str!("../../../fixtures/profiles2/mtb.brf")),
    (
        "shortest",
        include_str!("../../../fixtures/profiles2/shortest.brf"),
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
    pub fn gpx(&self) -> String {
        format_track(&self.track, OutputFormat::Gpx)
    }

    pub fn geojson(&self) -> &str {
        &self.geojson
    }

    pub fn kml(&self) -> String {
        format_track(&self.track, OutputFormat::Kml)
    }

    pub fn csv(&self) -> String {
        format_track(&self.track, OutputFormat::Csv)
    }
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
        let base = filename
            .trim()
            .strip_suffix(".rd5")
            .unwrap_or(filename.trim());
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
                "No local .rd5 tiles loaded. Open the Data tab to load a .rd5 file into browser WASM."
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

    #[test]
    fn embedded_lookups_and_profiles_compile() {
        let lookups = embedded_lookups().expect("embedded lookups.dat must parse");
        let empty = HashMap::new();
        for &(name, src) in EMBEDDED_PROFILES {
            CompiledProfile::compile(name, src, Arc::clone(&lookups), &empty, false)
                .unwrap_or_else(|e| panic!("embedded profile `{name}` failed to compile: {e}"));
        }
    }
}

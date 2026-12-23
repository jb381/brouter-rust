//! Hybrid OpenStreetMap POI search:
//! 1. Local server `.bpoi` index (`POST /api/pois/query`) when covered & available
//! 2. Seamless blend (`Hybrid`) when local coverage is partial (merges local + live by typed OSM ID)
//! 3. Live OSM chain (Geofabrik Postpass primary -> continental Dresel Overpass -> global Private.coffee Overpass)
//!
//! All classification, URL sanitization, corridor projection, and hybrid merging are delegated to
//! the shared `brouter-pois` crate so there is zero drift between local and live results.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};

use brouter_pois::{
    DEFAULT_POI_QUERY_LIMIT, OsmElementType, OsmId, PoiCoverage, PoiQueryLimits, PoiQueryRequest,
    PoiQueryResponse, PoiQueryScope, PoiResultSource, PoiStatusResponse, RouteSample, TagLookup,
    extract_poi_record, materialize_osm_poi, merge_hybrid_pois, needs_potable_tag,
    project_onto_route, route_bounds_padded, route_length_m, simplify_route_for_corridor,
    sort_osm_pois, tags_for,
};
use gloo_net::http::Request;

use super::{MapBounds, OsmPoi, PoiCategory, route_samples};
use crate::api::{RoutePoint, encode_uri_component};

const LOCAL_POI_QUERY_ENDPOINT: &str = "/api/pois/query";
const LOCAL_POI_STATUS_ENDPOINT: &str = "/api/pois/status";
const POSTPASS_ENDPOINT: &str = "https://postpass.geofabrik.de/api/interpreter";
const OVERPASS_DRESEL_EUROPE: &str = "https://ovp.dresel.systems/api/interpreter";
const OVERPASS_DRESEL_NA: &str = "https://ovp.dresel.systems/api-na/interpreter";
const OVERPASS_DRESEL_CA: &str = "https://ovp.dresel.systems/api-ca/interpreter";
const OVERPASS_DRESEL_SA: &str = "https://ovp.dresel.systems/api-sa/interpreter";
const OVERPASS_DRESEL_AS: &str = "https://ovp.dresel.systems/api-as/interpreter";
const OVERPASS_DRESEL_AF: &str = "https://ovp.dresel.systems/api-af/interpreter";
const OVERPASS_DRESEL_OC: &str = "https://ovp.dresel.systems/api-oc/interpreter";
const OVERPASS_PRIVATE_COFFEE: &str = "https://overpass.private.coffee/api/interpreter";

const POI_QUERY_LIMIT: usize = DEFAULT_POI_QUERY_LIMIT;
const POI_CACHE_MAX_ENTRIES: usize = 16;
const POI_CACHE_TTL_MS: f64 = 5.0 * 60.0 * 1000.0;

/// Geographic scope for an OpenStreetMap POI search.
#[derive(Debug, Clone)]
pub enum PoiSearchScope {
    Corridor {
        route_points: Vec<RoutePoint>,
        radius_m: u32,
    },
    Viewport {
        bounds: MapBounds,
        route_points: Option<Vec<RoutePoint>>,
    },
}

/// Typed provenance metadata rendered alongside POI search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoiSearchMeta {
    pub source: PoiResultSource,
    pub coverage: PoiCoverage,
    pub truncated: bool,
    pub release: Option<String>,
    pub built_at: Option<u64>,
    pub source_timestamp: Option<u64>,
    pub tiles_read: usize,
    pub required_cells: u32,
    pub covered_cells: u32,
    pub live_provider: Option<String>,
    pub warning: Option<String>,
}

/// Complete POI search result returned to the Explore UI.
#[derive(Debug, Clone, PartialEq)]
pub struct PoiSearchResult {
    pub pois: Vec<OsmPoi>,
    pub meta: PoiSearchMeta,
}

/// Formats a Unix timestamp (seconds) as a compact human-readable relative age (`"just now"`,
/// `"3h ago"`, `"4d ago"`).
pub fn format_relative_age(ts_secs: u64, now_secs: u64) -> String {
    if now_secs <= ts_secs {
        return "just now".to_owned();
    }
    let delta = now_secs - ts_secs;
    if delta < 3600 {
        let mins = (delta / 60).max(1);
        format!("{mins}m ago")
    } else if delta < 86_400 {
        let hrs = delta / 3600;
        format!("{hrs}h ago")
    } else {
        let days = delta / 86_400;
        format!("{days}d ago")
    }
}

/// Lazily fetches `GET /api/pois/status` for the Data/Offline panel (never called eagerly on boot).
pub async fn fetch_poi_index_status() -> Result<PoiStatusResponse, String> {
    let signal = web_sys::AbortSignal::timeout_with_u32(4_000);
    let resp = Request::get(LOCAL_POI_STATUS_ENDPOINT)
        .abort_signal(Some(&signal))
        .send()
        .await
        .map_err(|e| format!("Failed checking server POI index: {e}"))?;
    if !resp.ok() {
        return Err(format!("Server POI status HTTP {}", resp.status()));
    }
    resp.json::<PoiStatusResponse>()
        .await
        .map_err(|e| format!("Invalid POI status JSON: {e}"))
}

struct JsonTagLookup<'a>(&'a serde_json::Map<String, serde_json::Value>);

impl TagLookup for JsonTagLookup<'_> {
    fn get_tag(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.as_str())
    }
}

/// Approximate coverage. Empty regional responses are checked against the global mirror.
fn dresel_regional_endpoint(bounds: MapBounds) -> Option<&'static str> {
    if !bounds.is_valid() {
        return None;
    }
    const REGIONS: &[(&str, f64, f64, f64, f64)] = &[
        (OVERPASS_DRESEL_EUROPE, 36.0, -11.0, 71.0, 30.0),
        (OVERPASS_DRESEL_NA, 24.0, -168.0, 72.0, -52.0),
        (OVERPASS_DRESEL_CA, 7.5, -92.0, 21.5, -77.5),
        (OVERPASS_DRESEL_SA, -56.0, -82.0, 11.0, -34.0),
        (OVERPASS_DRESEL_AS, -10.0, 60.0, 56.0, 150.0),
        (OVERPASS_DRESEL_AF, -35.5, -18.0, 34.5, 52.0),
        (OVERPASS_DRESEL_OC, -48.0, 112.0, -10.0, 179.5),
    ];
    REGIONS
        .iter()
        .find(|&&(_, s, w, n, e)| {
            bounds.south >= s && bounds.north <= n && bounds.west >= w && bounds.east <= e
        })
        .map(|&(url, ..)| url)
}

/// Returns the ordered list of Overpass fallback endpoints for a geographic bounding box.
fn overpass_endpoints_for_bounds(bounds: MapBounds) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(2);
    if let Some(regional) = dresel_regional_endpoint(bounds) {
        out.push(regional);
    }
    out.push(OVERPASS_PRIVATE_COFFEE);
    out
}

fn endpoint_display_name(endpoint: &str) -> &'static str {
    if endpoint == POSTPASS_ENDPOINT {
        "Geofabrik Postpass"
    } else if endpoint == OVERPASS_PRIVATE_COFFEE {
        "Overpass (global)"
    } else {
        "Overpass (regional)"
    }
}

/// Splits a route into 1..=4 tight padded bounding boxes for fast Overpass fallback queries.
fn route_corridor_bboxes(points: &[RouteSample], radius_m: u32) -> Vec<MapBounds> {
    let Some(full) = route_bounds_padded(points, radius_m) else {
        return Vec::new();
    };
    if full.area_deg_sq() <= 0.08 || points.len() <= 4 {
        return vec![full];
    }
    let chunks = if full.area_deg_sq() > 0.35 { 4 } else { 3 };
    let chunk_len = points.len().div_ceil(chunks).max(2);
    let mut boxes = Vec::with_capacity(chunks);
    let mut start = 0usize;
    while start < points.len() {
        let end = (start + chunk_len).min(points.len());
        let slice_start = start.saturating_sub(1);
        if let Some(b) = route_bounds_padded(&points[slice_start..end], radius_m) {
            boxes.push(b);
        }
        start = end;
    }
    boxes
}

fn selected_tags(categories: &[PoiCategory]) -> impl Iterator<Item = (&'static str, &'static str)> {
    PoiCategory::ALL
        .into_iter()
        .filter(|cat| categories.contains(cat))
        .flat_map(|cat| tags_for(cat).iter().copied())
}

fn build_postpass_tag_filter(categories: &[PoiCategory]) -> Option<String> {
    let clauses: Vec<_> = selected_tags(categories)
        .map(|(key, value)| {
            let water = if needs_potable_tag(key) {
                r#","drinking_water":"yes""#
            } else {
                ""
            };
            format!(r#"tags @> '{{"{key}":"{value}"{water}}}'"#)
        })
        .collect();
    (!clauses.is_empty()).then(|| format!("({})", clauses.join(" OR ")))
}

// Merge values sharing a key to avoid repeating scans for each category.
fn build_overpass_clauses(categories: &[PoiCategory]) -> Vec<String> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (key, value) in selected_tags(categories) {
        groups.entry(key).or_default().push(value);
    }
    groups
        .into_iter()
        .map(|(key, values)| {
            let mut clause = if values.len() == 1 {
                format!(r#"["{key}"="{}"]"#, values[0])
            } else {
                format!(r#"["{key}"~"^({})$"]"#, values.join("|"))
            };
            if needs_potable_tag(key) {
                clause.push_str(r#"["drinking_water"="yes"]"#);
            }
            clause
        })
        .collect()
}

/// Builds a Postpass SQL query for selected categories inside a map viewport bounding box.
fn build_postpass_bbox_query(categories: &[PoiCategory], bounds: MapBounds) -> Option<String> {
    if !bounds.is_valid() {
        return None;
    }
    let where_tags = build_postpass_tag_filter(categories)?;
    Some(format!(
        "SELECT osm_id, osm_type, tags, ST_PointOnSurface(geom) AS geom\n\
         FROM postpass_pointpolygon\n\
         WHERE geom && ST_MakeEnvelope({:.5},{:.5},{:.5},{:.5},4326)\n\
           AND {where_tags}\n\
         LIMIT {POI_QUERY_LIMIT}",
        bounds.west, bounds.south, bounds.east, bounds.north,
    ))
}

/// Builds a Postpass SQL query for selected categories within `radius_m` of a route polyline.
fn build_postpass_corridor_query(
    categories: &[PoiCategory],
    route_points: &[RouteSample],
    radius_m: u32,
) -> Option<String> {
    if route_points.len() < 2 {
        return None;
    }
    let where_tags = build_postpass_tag_filter(categories)?;
    let clamped_radius = radius_m.clamp(100, 5000);
    let (simplified, padding) = simplify_route_for_corridor(route_points, clamped_radius, 256);
    if simplified.len() < 2 {
        return None;
    }
    let env = route_bounds_padded(route_points, clamped_radius)?;
    let search_radius = clamped_radius.saturating_add(padding);
    let wkt_coords: Vec<String> = simplified
        .iter()
        .map(|(lat, lon)| format!("{lon:.5} {lat:.5}"))
        .collect();
    let wkt = format!("LINESTRING({})", wkt_coords.join(","));

    Some(format!(
        "WITH r AS (\n\
           SELECT ST_GeomFromText('{wkt}', 4326) AS line\n\
         ),\n\
         hits AS (\n\
           SELECT p.osm_id, p.osm_type, p.tags, ST_PointOnSurface(p.geom) AS pt,\n\
                  CASE WHEN ST_Length(r.line) > 0 THEN LEAST(19, floor(ST_LineLocatePoint(r.line, ST_PointOnSurface(p.geom)) * 20)) ELSE 0 END AS bucket,\n\
                  ST_Distance(p.geom, r.line) AS dist\n\
           FROM postpass_pointpolygon p, r\n\
           WHERE p.geom && ST_MakeEnvelope({:.5},{:.5},{:.5},{:.5},4326)\n\
             AND ST_DWithin(p.geom::geography, r.line::geography, {search_radius})\n\
             AND {where_tags}\n\
         ),\n\
         ranked AS (\n\
           SELECT osm_id, osm_type, tags, pt, bucket,\n\
                  row_number() OVER (PARTITION BY bucket ORDER BY dist, osm_id) AS rn\n\
           FROM hits\n\
         )\n\
         SELECT osm_id, osm_type, tags, pt AS geom\n\
         FROM ranked\n\
         ORDER BY rn, bucket\n\
         LIMIT {POI_QUERY_LIMIT}",
        env.west, env.south, env.east, env.north,
    ))
}

/// Builds an optimized Overpass QL query for selected categories inside a map viewport bounding box.
fn build_overpass_bbox_query(categories: &[PoiCategory], bounds: MapBounds) -> Option<String> {
    if !bounds.is_valid() {
        return None;
    }
    let clauses = build_overpass_clauses(categories);
    if clauses.is_empty() {
        return None;
    }
    let mut body = format!(
        "[out:json][timeout:5][bbox:{:.5},{:.5},{:.5},{:.5}];\n(\n",
        bounds.south, bounds.west, bounds.north, bounds.east
    );
    for clause in clauses {
        body.push_str(&format!("  nwr{clause};\n"));
    }
    body.push_str(&format!(");\nout tags center qt {POI_QUERY_LIMIT};"));
    Some(body)
}

/// Builds an optimized Overpass QL fallback query for a route corridor using tight padded bboxes.
fn build_overpass_corridor_query(
    categories: &[PoiCategory],
    route_points: &[RouteSample],
    radius_m: u32,
) -> Option<String> {
    if route_points.len() < 2 {
        return None;
    }
    let clauses = build_overpass_clauses(categories);
    if clauses.is_empty() {
        return None;
    }
    let boxes = route_corridor_bboxes(route_points, radius_m);
    if boxes.is_empty() {
        return None;
    }
    if boxes.len() == 1 {
        return build_overpass_bbox_query(categories, boxes[0]);
    }
    let mut body = "[out:json][timeout:5];\n(\n".to_owned();
    for b in boxes {
        let bbox = format!("{:.5},{:.5},{:.5},{:.5}", b.south, b.west, b.north, b.east);
        for clause in &clauses {
            body.push_str(&format!("  nwr{clause}({bbox});\n"));
        }
    }
    body.push_str(&format!(");\nout tags center qt {POI_QUERY_LIMIT};"));
    Some(body)
}

fn build_osm_poi(
    el_type: &str,
    el_id: u64,
    (lat, lon): (f64, f64),
    tags: &serde_json::Map<String, serde_json::Value>,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RouteSample]>,
    seen: &mut HashSet<String>,
) -> Option<OsmPoi> {
    let osm_type = OsmElementType::parse_wire(el_type)?;
    let osm_id = OsmId::new(osm_type, el_id);
    let key = osm_id.key();
    if !seen.insert(key) {
        return None;
    }
    let record = extract_poi_record(osm_id, lat, lon, &JsonTagLookup(tags), requested_categories)?;
    Some(materialize_osm_poi(&record, route_points))
}

fn parse_postpass_response(
    raw: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RouteSample]>,
) -> Result<(Vec<OsmPoi>, usize), String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Postpass JSON parse error: {e}"))?;
    if val.get("type").and_then(|v| v.as_str()) != Some("FeatureCollection") {
        return Err("Postpass response is not a GeoJSON FeatureCollection".to_owned());
    }
    let features = val
        .get("features")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Postpass response missing features array".to_owned())?;

    let mut seen = HashSet::new();
    let mut pois = Vec::with_capacity(features.len());
    for feat in features {
        let Some(props) = feat.get("properties").and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(el_type) = props.get("osm_type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(el_id) = props
            .get("osm_id")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(i64::unsigned_abs)))
        else {
            continue;
        };
        let Some(coords) = feat
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(|c| c.as_array())
        else {
            continue;
        };
        let (Some(lon), Some(lat)) = (
            coords.first().and_then(|v| v.as_f64()),
            coords.get(1).and_then(|v| v.as_f64()),
        ) else {
            continue;
        };
        let Some(tags) = props.get("tags").and_then(|v| v.as_object()) else {
            continue;
        };
        if let Some(poi) = build_osm_poi(
            el_type,
            el_id,
            (lat, lon),
            tags,
            requested_categories,
            route_points,
            &mut seen,
        ) {
            pois.push(poi);
        }
    }

    if !features.is_empty() && seen.is_empty() {
        return Err("Postpass returned no readable features".to_owned());
    }
    sort_osm_pois(&mut pois);
    Ok((pois, features.len()))
}

fn parse_overpass_response(
    raw: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RouteSample]>,
) -> Result<(Vec<OsmPoi>, usize), String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Overpass JSON parse error: {e}"))?;
    if val
        .get("remark")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        return Err("Incomplete Overpass response".to_owned());
    }
    let elements = val
        .get("elements")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Overpass response missing elements array".to_owned())?;

    let mut seen = HashSet::new();
    let mut pois = Vec::with_capacity(elements.len());
    for el in elements {
        let Some(el_type) = el.get("type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(el_id) = el.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let lat_lon =
            |obj: &serde_json::Value| Some((obj.get("lat")?.as_f64()?, obj.get("lon")?.as_f64()?));
        let Some((lat, lon)) = lat_lon(el).or_else(|| el.get("center").and_then(lat_lon)) else {
            continue;
        };
        let Some(tags) = el.get("tags").and_then(|v| v.as_object()) else {
            continue;
        };
        if let Some(poi) = build_osm_poi(
            el_type,
            el_id,
            (lat, lon),
            tags,
            requested_categories,
            route_points,
            &mut seen,
        ) {
            pois.push(poi);
        }
    }

    if !elements.is_empty() && seen.is_empty() {
        return Err("Overpass returned no readable elements".to_owned());
    }
    sort_osm_pois(&mut pois);
    Ok((pois, elements.len()))
}

// ---------------------------------------------------------------------------
// Client-side POI cache (preserves provenance; never reuses Partial/truncated as supersets)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PoiGeoKey {
    Corridor(u64),
    Viewport {
        bounds: [u64; 4],
        route: Option<u64>,
    },
}

fn within_radius(poi: &OsmPoi, radius: Option<u32>) -> bool {
    radius.is_none_or(|r| poi.off_route_m.is_some_and(|off| off <= f64::from(r)))
}

#[derive(Debug, Clone)]
struct PoiCacheEntry {
    geo: PoiGeoKey,
    radius_m: Option<u32>,
    categories: HashSet<PoiCategory>,
    stored_at_ms: f64,
    result: PoiSearchResult,
}

#[derive(Default)]
struct PoiCache {
    entries: VecDeque<PoiCacheEntry>,
}

impl PoiCache {
    fn lookup(
        &mut self,
        geo: &PoiGeoKey,
        radius_m: Option<u32>,
        categories: &[PoiCategory],
        now_ms: f64,
    ) -> Option<PoiSearchResult> {
        self.entries
            .retain(|e| now_ms - e.stored_at_ms <= POI_CACHE_TTL_MS);
        let req_set: HashSet<PoiCategory> = categories.iter().copied().collect();
        if req_set.is_empty() {
            return None;
        }
        // 1. Exact match (valid even when capped, but avoid caching failed-live partial warnings forever)
        for entry in self.entries.iter().rev() {
            if entry.geo == *geo
                && entry.radius_m == radius_m
                && entry.categories == req_set
                && entry.result.meta.warning.is_none()
            {
                return Some(entry.result.clone());
            }
        }
        // 2. Authoritative non-truncated, complete-coverage superset narrowing
        for entry in self.entries.iter().rev() {
            if entry.result.meta.truncated
                || entry.result.meta.coverage != PoiCoverage::Complete
                || entry.result.meta.warning.is_some()
                || entry.geo != *geo
            {
                continue;
            }
            if !req_set.is_subset(&entry.categories) {
                continue;
            }
            if entry.radius_m < radius_m {
                continue;
            }
            let filtered: Vec<OsmPoi> = entry
                .result
                .pois
                .iter()
                .filter(|p| req_set.contains(&p.category) && within_radius(p, radius_m))
                .cloned()
                .collect();
            return Some(PoiSearchResult {
                pois: filtered,
                meta: entry.result.meta.clone(),
            });
        }
        None
    }

    fn insert(
        &mut self,
        geo: PoiGeoKey,
        radius_m: Option<u32>,
        categories: &[PoiCategory],
        now_ms: f64,
        result: PoiSearchResult,
    ) {
        if result.meta.warning.is_some() {
            return;
        }
        let cat_set: HashSet<PoiCategory> = categories.iter().copied().collect();
        self.entries
            .retain(|e| !(e.geo == geo && e.radius_m == radius_m && e.categories == cat_set));
        if self.entries.len() >= POI_CACHE_MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(PoiCacheEntry {
            geo,
            radius_m,
            categories: cat_set,
            stored_at_ms: now_ms,
            result,
        });
    }
}

thread_local! {
    static POI_CACHE: RefCell<PoiCache> = RefCell::new(PoiCache::default());
}

fn route_fingerprint(points: &[RoutePoint]) -> u64 {
    let mut hash = DefaultHasher::new();
    for p in points {
        [p.lon.to_bits(), p.lat.to_bits(), p.cum_dist_m.to_bits()].hash(&mut hash);
    }
    hash.finish()
}

fn scope_cache_key(scope: &PoiSearchScope) -> (PoiGeoKey, Option<u32>) {
    match scope {
        PoiSearchScope::Corridor {
            route_points,
            radius_m,
        } => (
            PoiGeoKey::Corridor(route_fingerprint(route_points)),
            Some((*radius_m).clamp(100, 5000)),
        ),
        PoiSearchScope::Viewport {
            bounds,
            route_points,
        } => (
            PoiGeoKey::Viewport {
                bounds: [bounds.south, bounds.west, bounds.north, bounds.east].map(f64::to_bits),
                route: route_points.as_deref().map(route_fingerprint),
            },
            None,
        ),
    }
}

fn route_fits_server_limits(pts: &[RoutePoint]) -> bool {
    let limits = PoiQueryLimits::default();
    if pts.len() < 2 || pts.len() > limits.max_route_vertices {
        return false;
    }
    route_length_m(&route_samples(pts)) <= limits.max_route_length_m
}

fn build_local_query_request(
    scope: &PoiSearchScope,
    requested_categories: &[PoiCategory],
) -> (PoiQueryRequest, bool) {
    let mut needs_client_projection = false;
    let api_scope = match scope {
        PoiSearchScope::Corridor {
            route_points,
            radius_m,
        } => PoiQueryScope::Corridor {
            points: route_points
                .iter()
                .map(|p| [p.lon, p.lat, p.cum_dist_m])
                .collect(),
            radius_m: (*radius_m).clamp(100, 5000),
        },
        PoiSearchScope::Viewport {
            bounds,
            route_points,
        } => {
            // Preserve server-side along-route ranking before the 300-result cap whenever the
            // active route fits server limits; fall back to client-side WASM projection only for
            // oversized routes so viewport searches never 422.
            let server_route_pts = match route_points {
                Some(pts) if pts.len() >= 2 && route_fits_server_limits(pts) => Some(
                    pts.iter()
                        .map(|p| [p.lon, p.lat, p.cum_dist_m])
                        .collect(),
                ),
                Some(pts) if pts.len() >= 2 => {
                    needs_client_projection = true;
                    None
                }
                _ => None,
            };
            PoiQueryScope::Bbox {
                bounds: [bounds.west, bounds.south, bounds.east, bounds.north],
                route_points: server_route_pts,
            }
        }
    };
    (
        PoiQueryRequest {
            scope: api_scope,
            categories: requested_categories.to_vec(),
            limit: Some(POI_QUERY_LIMIT),
        },
        needs_client_projection,
    )
}

async fn try_local_server_pois(
    scope: &PoiSearchScope,
    requested_categories: &[PoiCategory],
) -> Option<(PoiQueryResponse, bool)> {
    let (payload, needs_client_projection) = build_local_query_request(scope, requested_categories);
    let signal = web_sys::AbortSignal::timeout_with_u32(3_500);
    let req = Request::post(LOCAL_POI_QUERY_ENDPOINT)
        .abort_signal(Some(&signal))
        .json(&payload)
        .ok()?;
    let resp = req.send().await.ok()?;
    if !resp.ok() {
        return None;
    }
    let parsed = resp.json::<PoiQueryResponse>().await.ok()?;
    Some((parsed, needs_client_projection))
}

struct LiveQueryOutcome {
    pois: Vec<OsmPoi>,
    capped: bool,
    provider: &'static str,
}

async fn query_live_providers(
    scope: &PoiSearchScope,
    requested_categories: &[PoiCategory],
    radius: Option<u32>,
    on_status: &impl Fn(Option<&str>) -> bool,
) -> Result<LiveQueryOutcome, String> {
    let (postpass_sql, overpass_ql, bounds, samples_owned) = match scope {
        PoiSearchScope::Corridor {
            route_points,
            radius_m,
        } => {
            let samples = route_samples(route_points);
            let bounds = route_bounds_padded(&samples, *radius_m)
                .ok_or_else(|| "Route is too short to search.".to_owned())?;
            (
                build_postpass_corridor_query(requested_categories, &samples, *radius_m),
                build_overpass_corridor_query(requested_categories, &samples, *radius_m),
                bounds,
                Some(samples),
            )
        }
        PoiSearchScope::Viewport {
            bounds,
            route_points,
        } => (
            build_postpass_bbox_query(requested_categories, *bounds),
            build_overpass_bbox_query(requested_categories, *bounds),
            *bounds,
            route_points.as_deref().map(route_samples),
        ),
    };

    let mut rate_limited = false;
    let endpoints = std::iter::once(POSTPASS_ENDPOINT).chain(overpass_endpoints_for_bounds(bounds));
    for endpoint in endpoints {
        let postpass = endpoint == POSTPASS_ENDPOINT;
        let Some(query) = (if postpass {
            &postpass_sql
        } else {
            &overpass_ql
        }) else {
            continue;
        };
        if !postpass && !on_status(Some("Trying another OpenStreetMap server…")) {
            return Err("Search cancelled.".to_owned());
        }
        let signal = web_sys::AbortSignal::timeout_with_u32(if postpass { 8_000 } else { 6_000 });
        let Ok(req) = Request::post(endpoint)
            .abort_signal(Some(&signal))
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(format!("data={}", encode_uri_component(query)))
        else {
            continue;
        };
        let Ok(resp) = req.send().await else { continue };
        rate_limited |= resp.status() == 429;
        if !resp.ok() {
            continue;
        }
        let Ok(text) = resp.text().await else {
            continue;
        };
        let parse = if postpass {
            parse_postpass_response
        } else {
            parse_overpass_response
        };
        let Ok((mut pois, raw_count)) =
            parse(&text, requested_categories, samples_owned.as_deref())
        else {
            continue;
        };
        pois.retain(|p| within_radius(p, radius));
        let capped = raw_count >= POI_QUERY_LIMIT;
        if pois.is_empty() && (capped || (!postpass && endpoint != OVERPASS_PRIVATE_COFFEE)) {
            continue;
        }
        return Ok(LiveQueryOutcome {
            pois,
            capped,
            provider: endpoint_display_name(endpoint),
        });
    }

    if rate_limited {
        Err("POI searches are temporarily rate limited. Wait a minute and try again.".to_owned())
    } else {
        Err("Couldn’t load OpenStreetMap places. Try a smaller area, fewer categories or retry later.".to_owned())
    }
}

/// Hybrid local-first POI search:
/// - Complete local server coverage -> returns immediately without touching third-party APIs.
/// - Partial local coverage -> queries live OSM for the full scope and merges by typed OSM ID
///   (falling back to verified partial local results with a clear warning if live APIs fail).
/// - Uncovered / disabled / unreachable server -> uses live Postpass -> Overpass chain seamlessly.
pub async fn fetch_osm_pois(
    scope: &PoiSearchScope,
    requested_categories: &[PoiCategory],
    on_status: impl Fn(Option<&str>) -> bool,
) -> Result<PoiSearchResult, String> {
    if requested_categories.is_empty() {
        return Err("Select at least one POI category first.".to_owned());
    }

    let (geo_key, radius) = scope_cache_key(scope);
    if let Some(cached) = POI_CACHE.with(|c| {
        c.borrow_mut()
            .lookup(&geo_key, radius, requested_categories, js_sys::Date::now())
    }) {
        return Ok(cached);
    }

    // Step 1: Attempt local server `.bpoi` index first (fast, zero rate limits)
    let local_resp = try_local_server_pois(scope, requested_categories).await;
    if let Some((mut local, needs_client_projection)) = local_resp {
        if needs_client_projection
            && let PoiSearchScope::Viewport {
                route_points: Some(pts),
                ..
            } = scope
            && pts.len() >= 2
        {
            let samples = route_samples(pts);
            for poi in &mut local.pois {
                if let Some(proj) = project_onto_route(&samples, poi.lon, poi.lat) {
                    poi.route_dist_m = Some(proj.cum_dist_m);
                    poi.off_route_m = Some(proj.off_route_m);
                }
            }
            sort_osm_pois(&mut local.pois);
        }
        match local.coverage {
            PoiCoverage::Complete => {
                let result = PoiSearchResult {
                    pois: local.pois,
                    meta: PoiSearchMeta {
                        source: PoiResultSource::LocalIndex,
                        coverage: PoiCoverage::Complete,
                        truncated: local.truncated,
                        release: local.release,
                        built_at: local.built_at,
                        source_timestamp: local.source_timestamp,
                        tiles_read: local.tiles_read,
                        required_cells: local.required_cells,
                        covered_cells: local.covered_cells,
                        live_provider: None,
                        warning: None,
                    },
                };
                POI_CACHE.with(|c| {
                    c.borrow_mut().insert(
                        geo_key,
                        radius,
                        requested_categories,
                        js_sys::Date::now(),
                        result.clone(),
                    )
                });
                return Ok(result);
            }
            PoiCoverage::Partial => {
                if !on_status(Some("Combining local index with live OpenStreetMap…")) {
                    return Err("Search cancelled.".to_owned());
                }
                match query_live_providers(scope, requested_categories, radius, &on_status).await {
                    Ok(live) => {
                        let samples = match scope {
                            PoiSearchScope::Corridor { route_points, .. } => {
                                Some(route_samples(route_points))
                            }
                            PoiSearchScope::Viewport { route_points, .. } => {
                                route_points.as_deref().map(route_samples)
                            }
                        };
                        let (merged, merge_trunc) = merge_hybrid_pois(
                            local.pois,
                            live.pois,
                            samples.as_deref(),
                            radius,
                            POI_QUERY_LIMIT,
                        );
                        let result = PoiSearchResult {
                            pois: merged,
                            meta: PoiSearchMeta {
                                source: PoiResultSource::Hybrid,
                                coverage: PoiCoverage::Complete,
                                truncated: local.truncated || live.capped || merge_trunc,
                                release: local.release,
                                built_at: local.built_at,
                                source_timestamp: local.source_timestamp,
                                tiles_read: local.tiles_read,
                                required_cells: local.required_cells,
                                covered_cells: local.covered_cells,
                                live_provider: Some(live.provider.to_owned()),
                                warning: None,
                            },
                        };
                        POI_CACHE.with(|c| {
                            c.borrow_mut().insert(
                                geo_key,
                                radius,
                                requested_categories,
                                js_sys::Date::now(),
                                result.clone(),
                            )
                        });
                        return Ok(result);
                    }
                    Err(_) => {
                        // Graceful degradation: show verified partial local results with a clear warning!
                        return Ok(PoiSearchResult {
                            pois: local.pois,
                            meta: PoiSearchMeta {
                                source: PoiResultSource::LocalIndex,
                                coverage: PoiCoverage::Partial,
                                truncated: local.truncated,
                                release: local.release,
                                built_at: local.built_at,
                                source_timestamp: local.source_timestamp,
                                tiles_read: local.tiles_read,
                                required_cells: local.required_cells,
                                covered_cells: local.covered_cells,
                                live_provider: None,
                                warning: Some(
                                    "Showing verified local coverage only — live OpenStreetMap servers are unavailable."
                                        .to_owned(),
                                ),
                            },
                        });
                    }
                }
            }
            PoiCoverage::Uncovered => {
                // Fall through cleanly to live OSM providers
            }
        }
    }

    // Step 2: Live OSM fallback (Postpass -> continental Overpass -> global Overpass).
    // Always re-check cancellation before transmitting route data to third-party servers.
    if !on_status(None) {
        return Err("Search cancelled.".to_owned());
    }
    let live = query_live_providers(scope, requested_categories, radius, &on_status).await?;
    let result = PoiSearchResult {
        pois: live.pois,
        meta: PoiSearchMeta {
            source: PoiResultSource::LiveOsm,
            coverage: PoiCoverage::Complete,
            truncated: live.capped,
            release: None,
            built_at: None,
            source_timestamp: None,
            tiles_read: 0,
            required_cells: 0,
            covered_cells: 0,
            live_provider: Some(live.provider.to_owned()),
            warning: None,
        },
    };
    POI_CACHE.with(|c| {
        c.borrow_mut().insert(
            geo_key,
            radius,
            requested_categories,
            js_sys::Date::now(),
            result.clone(),
        )
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::tests::sample_route;
    use super::*;
    use brouter_pois::{classify_tags, sanitize_http_url, sanitize_strict_http_url};

    fn sample_meta(source: PoiResultSource, coverage: PoiCoverage, truncated: bool) -> PoiSearchMeta {
        PoiSearchMeta {
            source,
            coverage,
            truncated,
            release: Some("20261223".into()),
            built_at: Some(1_780_000_000),
            source_timestamp: Some(1_780_000_000),
            tiles_read: 1,
            required_cells: 10,
            covered_cells: if coverage == PoiCoverage::Complete { 10 } else { 5 },
            live_provider: None,
            warning: None,
        }
    }

    #[test]
    fn simplification_preserves_bends_or_pads_the_query() {
        let mut points = route_samples(&sample_route().points);
        points[1].lon += 0.01;
        let (line, padding) = simplify_route_for_corridor(&points, 100, 3);
        assert_eq!(line.len(), 3);
        assert_eq!(padding, 20);
        let (line, padding) = simplify_route_for_corridor(&points, 100, 2);
        assert_eq!(line.len(), 2);
        assert!((710..=720).contains(&padding));
    }

    #[test]
    fn viewport_cache_depends_on_route_geometry_and_distances() {
        let bounds = MapBounds {
            south: 50.0,
            west: 8.6,
            north: 50.1,
            east: 8.8,
        };
        let key = |route_points| {
            scope_cache_key(&PoiSearchScope::Viewport {
                bounds,
                route_points,
            })
        };
        let mut points = sample_route().points;
        let original = key(Some(points.clone()));
        assert_ne!(original, key(None));
        points[1].lon += 0.001;
        let edited = key(Some(points.clone()));
        assert_ne!(original, edited);
        points[1].cum_dist_m += 10.0;
        assert_ne!(edited, key(Some(points)));
    }

    #[test]
    fn overpass_query_builders_generate_valid_bbox_and_corridor_ql() {
        let bbox = MapBounds {
            south: 50.0,
            west: 8.6,
            north: 50.1,
            east: 8.8,
        };
        let ql = build_overpass_bbox_query(&[PoiCategory::Bike, PoiCategory::Water], bbox).unwrap();
        assert!(ql.contains("[bbox:50.00000,8.60000,50.10000,8.80000]"));
        assert!(ql.contains(r#"nwr["shop"="bicycle"];"#));
        assert!(ql.contains(
            r#"nwr["amenity"~"^(bicycle_repair_station|compressed_air|drinking_water)$"];"#
        ));
        assert!(ql.contains("out tags center qt 300;"));

        let samples = route_samples(&sample_route().points);
        let cql =
            build_overpass_corridor_query(&[PoiCategory::Lodging], &samples, 500).unwrap();
        assert!(cql.contains(
            r#"nwr["tourism"~"^(hotel|guest_house|hostel|motel|camp_site|alpine_hut|wilderness_hut)$"]"#
        ));
        assert!(!cql.contains("around:"));
        assert!(build_overpass_bbox_query(&[], bbox).is_none());
    }

    #[test]
    fn postpass_query_builders_use_indexed_envelope_gin_and_corridor_bucketing() {
        let bbox = MapBounds {
            south: 50.0,
            west: 8.6,
            north: 50.1,
            east: 8.8,
        };
        let sql =
            build_postpass_bbox_query(&[PoiCategory::Bike, PoiCategory::Water], bbox).unwrap();
        assert!(sql.contains("FROM postpass_pointpolygon"));
        assert!(sql.contains("ST_MakeEnvelope(8.60000,50.00000,8.80000,50.10000,4326)"));
        assert!(sql.contains(r#"tags @> '{"shop":"bicycle"}'"#));
        assert!(sql.contains(r#"tags @> '{"man_made":"water_tap","drinking_water":"yes"}'"#));
        assert!(sql.contains("LIMIT 300"));
        assert!(build_postpass_bbox_query(&[], bbox).is_none());

        let samples = route_samples(&sample_route().points);
        let csql =
            build_postpass_corridor_query(&[PoiCategory::Lodging], &samples, 500).unwrap();
        assert!(
            csql.contains("ST_GeomFromText('LINESTRING(8.68000 50.00000,8.68000 50.10000)', 4326)")
        );
        assert!(csql.contains("ST_DWithin(p.geom::geography, r.line::geography, 580)"));
        assert!(csql.contains("ST_LineLocatePoint"));
        assert!(csql.contains("ORDER BY rn, bucket"));
    }

    #[test]
    fn parse_postpass_handles_geojson_types_dedup_and_route_projection() {
        let raw = r#"{
          "type": "FeatureCollection",
          "features": [
            {
              "type": "Feature",
              "geometry": { "type": "Point", "coordinates": [8.681, 50.05] },
              "properties": {
                "osm_id": 101,
                "osm_type": "N",
                "tags": {
                  "name": "Radhaus Mitte",
                  "shop": "bicycle",
                  "opening_hours": "Mo-Fr 09:00-18:00",
                  "website": "radhaus.example.de",
                  "service:bicycle:pump": "yes"
                }
              }
            },
            {
              "type": "Feature",
              "geometry": { "type": "Point", "coordinates": [8.681, 50.05] },
              "properties": {
                "osm_id": 101,
                "osm_type": "N",
                "tags": { "name": "Duplicate", "shop": "bicycle" }
              }
            },
            {
              "type": "Feature",
              "geometry": { "type": "Point", "coordinates": [8.68, 50.025] },
              "properties": {
                "osm_id": 202,
                "osm_type": "W",
                "tags": { "name": "Rewe City", "shop": "supermarket", "phone": "+49 69 12345" }
              }
            },
            {
              "type": "Feature",
              "geometry": { "type": "Point", "coordinates": [8.68, 50.09] },
              "properties": {
                "osm_id": 303,
                "osm_type": "N",
                "tags": { "amenity": "drinking_water", "drinking_water": "no" }
              }
            }
          ]
        }"#;

        let samples = route_samples(&sample_route().points);
        let (pois, _) = parse_postpass_response(
            raw,
            &[PoiCategory::Bike, PoiCategory::FoodShop, PoiCategory::Water],
            Some(&samples),
        )
        .unwrap();

        assert_eq!(pois.len(), 2);
        assert_eq!(pois[0].id, "way/202");
        assert_eq!(pois[0].osm_url, "https://www.openstreetmap.org/way/202");
        assert!(pois[0].off_route_m.unwrap() < 5.0);
        assert!((pois[0].route_dist_m.unwrap() - 2780.0).abs() < 50.0);

        assert_eq!(pois[1].id, "node/101");
        assert_eq!(pois[1].name, "Radhaus Mitte");
        assert_eq!(
            pois[1].website.as_deref(),
            Some("https://radhaus.example.de")
        );

        for invalid in [
            "<html>502 Bad Gateway</html>",
            r#"{"type":"Error","message":"timeout"}"#,
            r#"{"type":"FeatureCollection"}"#,
            r#"{"type":"FeatureCollection","features":[{}]}"#,
        ] {
            assert!(parse_postpass_response(invalid, &[], None).is_err());
        }
        assert!(
            parse_postpass_response(r#"{"type":"FeatureCollection","features":[]}"#, &[], None)
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn poi_cache_reuses_authoritative_supersets_and_rejects_partial_or_capped_supersets() {
        let mut cache = PoiCache::default();
        let geo = PoiGeoKey::Corridor(1);
        let sample_pois = vec![
            OsmPoi {
                id: "node/1".into(),
                category: PoiCategory::Bike,
                name: "Near Bike".into(),
                lat: 50.0,
                lon: 8.68,
                detail: None,
                opening_hours: None,
                website: None,
                phone: None,
                osm_url: "https://www.openstreetmap.org/node/1".into(),
                route_dist_m: Some(100.0),
                off_route_m: Some(80.0),
            },
            OsmPoi {
                id: "node/2".into(),
                category: PoiCategory::Bike,
                name: "Far Bike".into(),
                lat: 50.01,
                lon: 8.69,
                detail: None,
                opening_hours: None,
                website: None,
                phone: None,
                osm_url: "https://www.openstreetmap.org/node/2".into(),
                route_dist_m: Some(200.0),
                off_route_m: Some(251.0),
            },
            OsmPoi {
                id: "node/3".into(),
                category: PoiCategory::Water,
                name: "Tap".into(),
                lat: 50.02,
                lon: 8.68,
                detail: None,
                opening_hours: None,
                website: None,
                phone: None,
                osm_url: "https://www.openstreetmap.org/node/3".into(),
                route_dist_m: Some(300.0),
                off_route_m: Some(50.0),
            },
        ];

        cache.insert(
            geo.clone(),
            Some(1000),
            &[PoiCategory::Bike, PoiCategory::Water],
            1_000.0,
            PoiSearchResult {
                pois: sample_pois.clone(),
                meta: sample_meta(PoiResultSource::LocalIndex, PoiCoverage::Complete, false),
            },
        );

        let narrowed = cache
            .lookup(&geo, Some(250), &[PoiCategory::Bike], 2_000.0)
            .expect("expected superset cache hit");
        assert_eq!(narrowed.pois.len(), 1);
        assert_eq!(narrowed.pois[0].id, "node/1");
        assert_eq!(narrowed.meta.source, PoiResultSource::LocalIndex);

        // Partial coverage entry MUST NOT serve narrowed subsets
        cache.insert(
            geo.clone(),
            Some(1000),
            &[PoiCategory::Bike, PoiCategory::Water],
            10_000.0,
            PoiSearchResult {
                pois: sample_pois,
                meta: sample_meta(PoiResultSource::LocalIndex, PoiCoverage::Partial, false),
            },
        );
        assert!(
            cache
                .lookup(&geo, Some(1000), &[PoiCategory::Bike], 11_000.0)
                .is_none()
        );
    }

    #[test]
    fn drinking_water_and_url_sanitizers_match_shared_brouter_pois_rules() {
        use serde_json::json;
        for (tags, potable) in [
            (json!({"man_made":"water_tap"}), false),
            (json!({"man_made":"water_tap","drinking_water":"conditional"}), false),
            (json!({"amenity":"drinking_water","drinking_water":"no"}), false),
            (json!({"natural":"spring","drinking_water":"boil"}), false),
            (json!({"man_made":"water_tap","drinking_water":"yes"}), true),
            (json!({"amenity":"drinking_water"}), true),
            (json!({"natural":"spring","drinking_water":"yes"}), true),
        ] {
            let category = classify_tags(&JsonTagLookup(tags.as_object().unwrap()), &[PoiCategory::Water]);
            assert_eq!(category.is_some(), potable, "{tags}");
        }
        assert_eq!(
            sanitize_http_url("radhaus.example.de"),
            Some("https://radhaus.example.de".into())
        );
        assert_eq!(sanitize_http_url("javascript:alert(1)"), None);
        assert_eq!(
            sanitize_strict_http_url("https://example.org/photo.jpg"),
            Some("https://example.org/photo.jpg".into())
        );
        assert_eq!(sanitize_strict_http_url("radhaus.example.de"), None);
    }

    #[test]
    fn format_relative_age_formats_minutes_hours_and_days() {
        assert_eq!(format_relative_age(1000, 1000), "just now");
        assert_eq!(format_relative_age(1000, 1600), "10m ago");
        assert_eq!(format_relative_age(1000, 1000 + 3 * 3600), "3h ago");
        assert_eq!(format_relative_age(1000, 1000 + 5 * 86_400), "5d ago");
    }
}

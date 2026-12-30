//! Place searches use Postpass for spatial queries and Overpass for failover.
use std::cell::RefCell;
use std::collections::{BTreeMap, BinaryHeap, HashSet, VecDeque, hash_map::DefaultHasher};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use brouter_util::FastBuildHasher;
use gloo_net::http::Request;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::{MapBounds, OsmPoi, PoiCategory, RouteProjectionIndex, route_areas_touch, same_path};
use crate::api::{ComputedRoute, RoutePoint, encode_uri_component};

const POSTPASS_ENDPOINT: &str = "https://postpass.geofabrik.de/api/interpreter";
const OVERPASS_DRESEL_EUROPE: &str = "https://ovp.dresel.systems/api/interpreter";
const OVERPASS_DRESEL_NA: &str = "https://ovp.dresel.systems/api-na/interpreter";
const OVERPASS_DRESEL_CA: &str = "https://ovp.dresel.systems/api-ca/interpreter";
const OVERPASS_DRESEL_SA: &str = "https://ovp.dresel.systems/api-sa/interpreter";
const OVERPASS_DRESEL_AS: &str = "https://ovp.dresel.systems/api-as/interpreter";
const OVERPASS_DRESEL_AF: &str = "https://ovp.dresel.systems/api-af/interpreter";
const OVERPASS_DRESEL_OC: &str = "https://ovp.dresel.systems/api-oc/interpreter";
const OVERPASS_PRIVATE_COFFEE: &str = "https://overpass.private.coffee/api/interpreter";

const POI_QUERY_LIMIT: usize = 300;
const POI_CACHE_MAX_ENTRIES: usize = 16;
const POI_CACHE_TTL_MS: f64 = 5.0 * 60.0 * 1000.0;

/// Geographic scope for an OpenStreetMap POI search.
#[derive(Debug, Clone)]
pub enum PoiSearchScope {
    Corridor {
        route: Arc<ComputedRoute>,
        radius_m: u32,
    },
    Viewport {
        bounds: MapBounds,
        route: Option<Arc<ComputedRoute>>,
    },
}

impl PoiSearchScope {
    fn route(&self) -> Option<&ComputedRoute> {
        match self {
            Self::Corridor { route, .. } => Some(route),
            Self::Viewport { route, .. } => route.as_deref(),
        }
    }

    fn radius_m(&self) -> Option<u32> {
        match self {
            Self::Corridor { radius_m, .. } => Some((*radius_m).clamp(100, 5000)),
            Self::Viewport { .. } => None,
        }
    }

    pub fn area_label(&self) -> String {
        match self {
            Self::Corridor { radius_m, .. } => format!("within {radius_m} m of the route"),
            Self::Viewport { .. } => "in this map view".to_owned(),
        }
    }

    /// The search followed a route other than `route`, so new sections were never searched.
    pub fn misses_parts_of(&self, route: &ComputedRoute) -> bool {
        matches!(self, Self::Corridor { route: searched, .. } if !same_path(searched, route))
    }

    /// The results are of no use for `route`: it is gone or leads somewhere else.
    pub fn is_obsolete_for(&self, route: Option<&ComputedRoute>) -> bool {
        match (self, route) {
            (Self::Corridor { .. }, None) => true,
            (Self::Corridor { route: old, .. }, Some(new)) => !route_areas_touch(old, new),
            (Self::Viewport { bounds, route: old }, Some(new)) => {
                !old.as_deref().is_some_and(|old| route_areas_touch(old, new))
                    && !route_bounds_padded(&new.points, 5000).is_some_and(|b| b.touches(bounds))
            }
            (Self::Viewport { .. }, None) => false,
        }
    }
}

/// One search as the user started it, so it can be repeated.
#[derive(Debug, Clone)]
pub struct PoiSearch {
    pub scope: PoiSearchScope,
    pub categories: Vec<PoiCategory>,
}

/// Everything a search returned. Kept whole, so undoing a route change restores the full list.
#[derive(Debug, Clone)]
pub struct FoundPlaces {
    pub search: PoiSearch,
    pub pois: Rc<[OsmPoi]>,
}

impl FoundPlaces {
    /// Measures the places against `route`. After a search along the route, places that are now
    /// farther away than the chosen distance are left out.
    pub fn for_route(&self, route: Option<&ComputedRoute>) -> Rc<[OsmPoi]> {
        let scope = &self.search.scope;
        let unchanged = match (scope.route(), route) {
            (None, None) => true,
            (Some(old), Some(new)) => same_path(old, new),
            _ => false,
        };
        if unchanged {
            return Rc::clone(&self.pois);
        }
        let index = route.map(|route| RouteProjectionIndex::new(&route.points));
        let mut pois: Vec<_> = self
            .pois
            .iter()
            .filter_map(|poi| {
                let hit = index.as_ref().and_then(|index| index.project(poi.lon, poi.lat));
                let poi = OsmPoi {
                    route_dist_m: hit.map(|hit| hit.cum_dist_m),
                    off_route_m: hit.map(|hit| hit.off_route_m),
                    ..poi.clone()
                };
                within_radius(&poi, scope.radius_m()).then_some(poi)
            })
            .collect();
        sort_osm_pois(&mut pois);
        pois.into()
    }

    /// `shown` places are left of the ones found.
    pub fn status(&self, shown: usize) -> String {
        let area = self.search.scope.area_label();
        match self.pois.len() {
            0 => format!("No matching places {area}."),
            total if shown < total => format!("Still {area}: {shown} of {total}."),
            1 => format!("Found 1 place {area}."),
            total => format!("Found {total} places {area}."),
        }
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

pub(super) fn route_bounds_padded(points: &[RoutePoint], radius_m: u32) -> Option<MapBounds> {
    let first = points.first()?;
    let (mut south, mut north) = (first.lat, first.lat);
    let (mut west, mut east) = (first.lon, first.lon);
    for p in points.iter().skip(1) {
        south = south.min(p.lat);
        north = north.max(p.lat);
        west = west.min(p.lon);
        east = east.max(p.lon);
    }
    let pad_m = f64::from(radius_m.clamp(100, 5000)) + 100.0;
    let dlat = pad_m / 111_320.0;
    let max_abs_lat = south.abs().max(north.abs());
    let dlon = pad_m / (111_320.0 * max_abs_lat.to_radians().cos().abs().max(0.15));
    Some(MapBounds {
        south: (south - dlat).max(-89.99),
        west: (west - dlon).max(-179.99),
        north: (north + dlat).min(89.99),
        east: (east + dlon).min(179.99),
    })
}

/// Splits a route into 1..=4 tight padded bounding boxes for fast Overpass fallback queries.
fn route_corridor_bboxes(points: &[RoutePoint], radius_m: u32) -> Vec<MapBounds> {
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

// Keep the two query languages and the response classifier in sync. Only
// these static keys and values are interpolated into the providers' queries.
fn tags_for(category: PoiCategory) -> &'static [(&'static str, &'static str)] {
    match category {
        PoiCategory::Bike => &[
            ("shop", "bicycle"),
            ("amenity", "bicycle_repair_station"),
            ("amenity", "compressed_air"),
        ],
        PoiCategory::Water => &[
            ("amenity", "drinking_water"),
            ("man_made", "water_tap"),
            ("natural", "spring"),
        ],
        PoiCategory::FoodShop => &[
            ("shop", "supermarket"),
            ("shop", "convenience"),
            ("shop", "bakery"),
        ],
        PoiCategory::Lodging => &[
            ("tourism", "hotel"),
            ("tourism", "guest_house"),
            ("tourism", "hostel"),
            ("tourism", "motel"),
            ("tourism", "camp_site"),
            ("tourism", "alpine_hut"),
            ("tourism", "wilderness_hut"),
        ],
        PoiCategory::Cafe => &[
            ("amenity", "cafe"),
            ("amenity", "restaurant"),
            ("amenity", "fast_food"),
            ("amenity", "biergarten"),
        ],
        PoiCategory::Transport => &[("railway", "station"), ("railway", "halt")],
        PoiCategory::Shelter => &[("amenity", "toilets"), ("amenity", "shelter")],
    }
}

fn selected_tags(categories: &[PoiCategory]) -> impl Iterator<Item = (&'static str, &'static str)> {
    PoiCategory::ALL
        .into_iter()
        .filter(|cat| categories.contains(cat))
        .flat_map(|cat| tags_for(cat).iter().copied())
}

fn needs_potable_tag(key: &str) -> bool {
    matches!(key, "man_made" | "natural")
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

/// Split the segment with the largest deviation first (Douglas-Peucker).
/// When the vertex budget is exhausted, expand the query by the remaining
/// deviation. Uniformly removing vertices could cut across an entire bend.
fn simplify_route_for_corridor(
    points: &[RoutePoint],
    radius_m: u32,
    max_points: usize,
) -> (Vec<(f64, f64)>, u32) {
    debug_assert!(points.len() >= 2 && max_points >= 2);
    let tolerance = (radius_m / 5).clamp(20, 80);
    let deviation = |start: usize, end: usize| {
        let a = &points[start];
        let b = &points[end];
        let mid_lat = (a.lat + b.lat) * 0.5;
        let m_per_lon = 111_320.0 * mid_lat.to_radians().cos().abs().max(0.01);
        let dx = (b.lon - a.lon) * m_per_lon;
        let dy = (b.lat - a.lat) * 111_320.0;
        let len_sq = dx * dx + dy * dy;

        let mut max_d_sq = 0.0_f64;
        let mut split_idx = start;
        for (idx, p) in points.iter().enumerate().take(end).skip(start + 1) {
            let px = (p.lon - a.lon) * m_per_lon;
            let py = (p.lat - a.lat) * 111_320.0;
            let t = if len_sq > 1e-6 {
                ((px * dx + py * dy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ex = px - t * dx;
            let ey = py - t * dy;
            let d_sq = ex * ex + ey * ey;
            if d_sq > max_d_sq {
                max_d_sq = d_sq;
                split_idx = idx;
            }
        }
        (max_d_sq.sqrt().ceil() as u32, start, split_idx, end)
    };

    let last = points.len() - 1;
    let mut keep = vec![0, last];
    let mut segments = BinaryHeap::from([deviation(0, last)]);
    let padding = loop {
        let (error, start, split, end) = segments.pop().unwrap();
        if error <= tolerance || keep.len() >= max_points {
            break error.max(tolerance);
        }
        keep.push(split);
        segments.push(deviation(start, split));
        segments.push(deviation(split, end));
    };
    keep.sort_unstable();
    let mut simplified: Vec<_> = keep
        .into_iter()
        .map(|idx| (points[idx].lat, points[idx].lon))
        .collect();
    simplified
        .dedup_by_key(|(lat, lon)| ((*lat * 1e5).round() as i32, (*lon * 1e5).round() as i32));
    (simplified, padding)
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
/// Uses round-robin bucketing along 20 route segments so dense start/end cities never starve
/// rural stretches of a long route.
fn build_postpass_corridor_query(
    categories: &[PoiCategory],
    route_points: &[RoutePoint],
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
        "WITH r AS MATERIALIZED (\n\
           SELECT line, ST_Length(line) > 0 AS has_len\n\
           FROM (SELECT ST_GeomFromText('{wkt}', 4326) AS line) AS g\n\
         ),\n\
         hits AS (\n\
           SELECT p.osm_id, p.osm_type, p.tags, ST_PointOnSurface(p.geom) AS pt,\n\
                  CASE WHEN r.has_len THEN LEAST(19, floor(ST_LineLocatePoint(r.line, ST_PointOnSurface(p.geom)) * 20)) ELSE 0 END AS bucket,\n\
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
        body.push_str(&format!("  nw{clause};\n"));
    }
    body.push_str(&format!(");\nout tags center qt {POI_QUERY_LIMIT};"));
    Some(body)
}

/// Builds an optimized Overpass QL fallback query for a route corridor using tight padded
/// bounding boxes (avoiding Overpass's slow polyline `around` filter which routinely times out).
/// Callers apply exact client-side `off_route_m <= radius_m` filtering against the full route.
fn build_overpass_corridor_query(
    categories: &[PoiCategory],
    route_points: &[RoutePoint],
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
            body.push_str(&format!("  nw{clause}({bbox});\n"));
        }
    }
    body.push_str(&format!(");\nout tags center qt {POI_QUERY_LIMIT};"));
    Some(body)
}

/// Deserializes a JSON string into `Some(String)` and silently ignores non-string values
/// (numbers, booleans, nulls, nested structures) so stray OSM tags never abort a 300-POI batch.
fn de_opt_string<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    struct LenientStr;
    impl<'de> Visitor<'de> for LenientStr {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("optional string")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(LenientStr)
}

/// Typed subset of OSM tags actually inspected for POI classification and popup metadata.
/// Unknown tags (e.g. `addr:*`, `wikidata`, `check_date`) are skipped directly during JSON parsing.
#[derive(Debug, Default, Deserialize)]
struct OsmTags {
    #[serde(default, deserialize_with = "de_opt_string")]
    shop: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    amenity: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    man_made: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    natural: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    tourism: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    railway: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    drinking_water: Option<String>,
    #[serde(default, rename = "service:bicycle:pump", deserialize_with = "de_opt_string")]
    service_bicycle_pump: Option<String>,
    #[serde(default, rename = "service:bicycle:tools", deserialize_with = "de_opt_string")]
    service_bicycle_tools: Option<String>,
    #[serde(default, rename = "service:bicycle:repair", deserialize_with = "de_opt_string")]
    service_bicycle_repair: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    fee: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    brand: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    operator: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    website: Option<String>,
    #[serde(default, rename = "contact:website", deserialize_with = "de_opt_string")]
    contact_website: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    phone: Option<String>,
    #[serde(default, rename = "contact:phone", deserialize_with = "de_opt_string")]
    contact_phone: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    opening_hours: Option<String>,
}

impl OsmTags {
    #[inline]
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "shop" => self.shop.as_deref(),
            "amenity" => self.amenity.as_deref(),
            "man_made" => self.man_made.as_deref(),
            "natural" => self.natural.as_deref(),
            "tourism" => self.tourism.as_deref(),
            "railway" => self.railway.as_deref(),
            "drinking_water" => self.drinking_water.as_deref(),
            "service:bicycle:pump" => self.service_bicycle_pump.as_deref(),
            "service:bicycle:tools" => self.service_bicycle_tools.as_deref(),
            "service:bicycle:repair" => self.service_bicycle_repair.as_deref(),
            "fee" => self.fee.as_deref(),
            "name" => self.name.as_deref(),
            "brand" => self.brand.as_deref(),
            "operator" => self.operator.as_deref(),
            "website" => self.website.as_deref(),
            "contact:website" => self.contact_website.as_deref(),
            "phone" => self.phone.as_deref(),
            "contact:phone" => self.contact_phone.as_deref(),
            "opening_hours" => self.opening_hours.as_deref(),
            _ => None,
        }
    }

    #[inline]
    fn trimmed(&self, key: &str) -> Option<&str> {
        self.get(key).map(str::trim).filter(|s| !s.is_empty())
    }
}

fn classify_osm_tags(tags: &OsmTags, allowed: &[PoiCategory]) -> Option<PoiCategory> {
    let get = |k: &str| tags.get(k).unwrap_or("");
    let candidate = PoiCategory::ALL.into_iter().find(|&cat| {
        tags_for(cat).iter().any(|&(key, value)| {
            get(key) == value
                && if needs_potable_tag(key) {
                    get("drinking_water") == "yes"
                } else {
                    cat != PoiCategory::Water || matches!(get("drinking_water"), "" | "yes")
                }
        })
    })?;
    (allowed.is_empty() || allowed.contains(&candidate)).then_some(candidate)
}

fn extract_poi_detail(tags: &OsmTags) -> Option<String> {
    let mut parts = Vec::new();
    for key in ["shop", "tourism", "amenity", "railway", "man_made"] {
        if let Some(val) = tags.trimmed(key) {
            parts.push(val.replace('_', " "));
            break;
        }
    }
    if tags.trimmed("service:bicycle:pump") == Some("yes") {
        parts.push("pump".to_owned());
    }
    if tags.trimmed("service:bicycle:tools") == Some("yes")
        || tags.trimmed("service:bicycle:repair") == Some("yes")
    {
        parts.push("repair".to_owned());
    }
    if tags.trimmed("fee") == Some("no") {
        parts.push("free".to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// Strict HTTP(S) URL sanitizer requiring an explicit `http://` or `https://` scheme.
fn sanitize_strict_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

pub(super) fn sanitize_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) || trimmed.starts_with("//") {
        return None;
    }
    if let Some(url) = sanitize_strict_http_url(trimmed) {
        return Some(url);
    }
    let before_slash = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    if before_slash.contains(':') {
        return None;
    }
    if trimmed.contains('.') {
        Some(format!("https://{trimmed}"))
    } else {
        None
    }
}

#[inline]
fn osm_element_code(el_type: &str) -> Option<(u8, &'static str)> {
    match el_type {
        "N" | "n" | "node" => Some((0, "node")),
        "W" | "w" | "way" => Some((1, "way")),
        "R" | "r" | "relation" => Some((2, "relation")),
        _ => None,
    }
}

fn build_osm_poi(
    (el_code, el_type, el_id): (u8, &'static str, u64),
    (lat, lon): (f64, f64),
    tags: &OsmTags,
    requested_categories: &[PoiCategory],
    route_index: Option<&RouteProjectionIndex<'_>>,
    seen: &mut HashSet<(u8, u64), FastBuildHasher>,
) -> Option<OsmPoi> {
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    if !seen.insert((el_code, el_id)) {
        return None;
    }
    let category = classify_osm_tags(tags, requested_categories)?;

    let get_tag = |k: &str| tags.trimmed(k).map(ToOwned::to_owned);
    let detail = extract_poi_detail(tags);
    let name = get_tag("name")
        .or_else(|| get_tag("brand"))
        .or_else(|| get_tag("operator"))
        .or_else(|| {
            detail.clone().map(|mut d| {
                if let Some(first) = d.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                d
            })
        })
        .unwrap_or_else(|| category.label().to_owned());

    let website = tags
        .trimmed("website")
        .or_else(|| tags.trimmed("contact:website"))
        .and_then(sanitize_http_url);
    let phone = get_tag("phone").or_else(|| get_tag("contact:phone"));
    let opening_hours = get_tag("opening_hours");
    let id = format!("{el_type}/{el_id}");
    let osm_url = format!("https://www.openstreetmap.org/{el_type}/{el_id}");

    let (route_dist_m, off_route_m) = route_index
        .and_then(|idx| idx.project(lon, lat))
        .map_or((None, None), |p| (Some(p.cum_dist_m), Some(p.off_route_m)));

    Some(OsmPoi {
        id,
        category,
        name,
        lat,
        lon,
        detail,
        opening_hours,
        website,
        phone,
        osm_url,
        route_dist_m,
        off_route_m,
    })
}

fn sort_osm_pois(pois: &mut [OsmPoi]) {
    pois.sort_by(|a, b| match (a.route_dist_m, b.route_dist_m) {
        (Some(da), Some(db)) => da
            .partial_cmp(&db)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name)),
        _ => a
            .category
            .id()
            .cmp(b.category.id())
            .then_with(|| a.name.cmp(&b.name)),
    });
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OsmId {
    Unsigned(u64),
    Signed(i64),
    Other(IgnoredAny),
}

impl OsmId {
    fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::Unsigned(v) => Some(v),
            Self::Signed(v) => Some(v.unsigned_abs()),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PostpassCoords {
    Point2(f64, f64),
    Point3(f64, f64, #[allow(dead_code)] f64),
    Other(IgnoredAny),
}

impl PostpassCoords {
    fn as_lon_lat(&self) -> Option<(f64, f64)> {
        match *self {
            Self::Point2(lon, lat) | Self::Point3(lon, lat, _) => Some((lon, lat)),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct PostpassGeometry {
    coordinates: Option<PostpassCoords>,
}

#[derive(Deserialize)]
struct PostpassProperties {
    osm_id: Option<OsmId>,
    osm_type: Option<String>,
    tags: Option<OsmTags>,
}

#[derive(Deserialize)]
struct PostpassFeature {
    properties: Option<PostpassProperties>,
    geometry: Option<PostpassGeometry>,
}

#[derive(Deserialize)]
struct PostpassResponse {
    #[serde(rename = "type")]
    kind: Option<String>,
    features: Option<Vec<PostpassFeature>>,
}

fn parse_postpass_response(
    raw: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RoutePoint]>,
) -> Result<(Vec<OsmPoi>, usize), String> {
    let parsed: PostpassResponse =
        serde_json::from_str(raw).map_err(|e| format!("Postpass JSON parse error: {e}"))?;
    if parsed.kind.as_deref() != Some("FeatureCollection") {
        return Err("Postpass response is not a GeoJSON FeatureCollection".to_owned());
    }
    let features = parsed
        .features
        .ok_or_else(|| "Postpass response missing features array".to_owned())?;

    let route_index = route_points.map(RouteProjectionIndex::new);
    let mut seen = HashSet::with_capacity_and_hasher(features.len(), FastBuildHasher);
    let mut pois = Vec::with_capacity(features.len());
    for feat in &features {
        let Some(props) = feat.properties.as_ref() else {
            continue;
        };
        let Some((el_code, el_type)) = props.osm_type.as_deref().and_then(osm_element_code) else {
            continue;
        };
        let Some(el_id) = props.osm_id.as_ref().and_then(OsmId::as_u64) else {
            continue;
        };
        let Some((lon, lat)) = feat
            .geometry
            .as_ref()
            .and_then(|g| g.coordinates.as_ref())
            .and_then(PostpassCoords::as_lon_lat)
        else {
            continue;
        };
        let Some(tags) = props.tags.as_ref() else {
            continue;
        };
        if let Some(poi) = build_osm_poi(
            (el_code, el_type, el_id),
            (lat, lon),
            tags,
            requested_categories,
            route_index.as_ref(),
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

#[derive(Deserialize)]
struct OverpassCenter {
    lat: Option<f64>,
    lon: Option<f64>,
}

#[derive(Deserialize)]
struct OverpassElement {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<u64>,
    lat: Option<f64>,
    lon: Option<f64>,
    center: Option<OverpassCenter>,
    tags: Option<OsmTags>,
}

#[derive(Deserialize)]
struct OverpassResponse {
    remark: Option<String>,
    elements: Option<Vec<OverpassElement>>,
}

fn parse_overpass_response(
    raw: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RoutePoint]>,
) -> Result<(Vec<OsmPoi>, usize), String> {
    let parsed: OverpassResponse =
        serde_json::from_str(raw).map_err(|e| format!("Overpass JSON parse error: {e}"))?;
    // Overpass can return HTTP 200 and a partial or empty result on timeout.
    if parsed.remark.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err("Incomplete Overpass response".to_owned());
    }
    let elements = parsed
        .elements
        .ok_or_else(|| "Overpass response missing elements array".to_owned())?;

    let route_index = route_points.map(RouteProjectionIndex::new);
    let mut seen = HashSet::with_capacity_and_hasher(elements.len(), FastBuildHasher);
    let mut pois = Vec::with_capacity(elements.len());
    for el in &elements {
        let Some((el_code, el_type)) = el.kind.as_deref().and_then(osm_element_code) else {
            continue;
        };
        let Some(el_id) = el.id else {
            continue;
        };
        let coords = el.lat.zip(el.lon).or_else(|| {
            el.center
                .as_ref()
                .and_then(|c| c.lat.zip(c.lon))
        });
        let Some((lat, lon)) = coords else {
            continue;
        };
        let Some(tags) = el.tags.as_ref() else {
            continue;
        };
        if let Some(poi) = build_osm_poi(
            (el_code, el_type, el_id),
            (lat, lon),
            tags,
            requested_categories,
            route_index.as_ref(),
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
// Client-side POI cache (avoids redundant network hits on category/radius tweaks)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PoiGeoKey {
    Corridor(u64),
    Viewport {
        bounds: [i32; 4],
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
    was_capped: bool,
    stored_at_ms: f64,
    pois: Rc<[OsmPoi]>,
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
    ) -> Option<Rc<[OsmPoi]>> {
        self.entries.retain(|e| {
            let age = now_ms - e.stored_at_ms;
            (0.0..=POI_CACHE_TTL_MS).contains(&age)
        });
        let req_set: HashSet<PoiCategory> = categories.iter().copied().collect();
        if req_set.is_empty() {
            return None;
        }
        // 1. Exact match (valid even when capped) — O(1) Rc clone, zero POI cloning
        for entry in self.entries.iter().rev() {
            if entry.geo == *geo && entry.radius_m == radius_m && entry.categories == req_set {
                return Some(Rc::clone(&entry.pois));
            }
        }
        // 2. Non-capped superset match: same route/viewport, superset of categories, radius >= requested
        for entry in self.entries.iter().rev() {
            if entry.was_capped || entry.geo != *geo {
                continue;
            }
            if !req_set.is_subset(&entry.categories) {
                continue;
            }
            if entry.radius_m < radius_m {
                continue;
            }
            let filtered: Vec<OsmPoi> = entry
                .pois
                .iter()
                .filter(|p| req_set.contains(&p.category) && within_radius(p, radius_m))
                .cloned()
                .collect();
            return Some(Rc::from(filtered));
        }
        None
    }

    fn insert(
        &mut self,
        geo: PoiGeoKey,
        radius_m: Option<u32>,
        categories: &[PoiCategory],
        was_capped: bool,
        now_ms: f64,
        pois: Rc<[OsmPoi]>,
    ) {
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
            was_capped,
            stored_at_ms: now_ms,
            pois,
        });
    }
}

thread_local! {
    static POI_CACHE: RefCell<PoiCache> = RefCell::new(PoiCache::default());
}

// Include the entire route in both keys because area results also display
// projected distances. Edits can leave the endpoints and total length unchanged.
fn route_fingerprint(points: &[RoutePoint]) -> u64 {
    let mut hash = DefaultHasher::new();
    for p in points {
        [p.lon.to_bits(), p.lat.to_bits(), p.cum_dist_m.to_bits()].hash(&mut hash);
    }
    hash.finish()
}

fn scope_cache_key(scope: &PoiSearchScope) -> (PoiGeoKey, Option<u32>) {
    let geo = match scope {
        PoiSearchScope::Corridor { route, .. } => {
            PoiGeoKey::Corridor(route_fingerprint(&route.points))
        }
        PoiSearchScope::Viewport { bounds, route } => PoiGeoKey::Viewport {
            // Quantize to 1e-5 deg (~1.1 m), matching Postpass/Overpass {:.5} formatting.
            bounds: [bounds.south, bounds.west, bounds.north, bounds.east]
                .map(|d| (d * 1e5).round() as i32),
            route: route.as_ref().map(|route| route_fingerprint(&route.points)),
        },
    };
    (geo, scope.radius_m())
}

/// Only user-initiated searches reach a provider. Try one at a time and
/// avoid the much slower polyline "around" scan when falling back to Overpass.
pub async fn fetch_osm_pois(
    scope: &PoiSearchScope,
    requested_categories: &[PoiCategory],
    on_fallback: impl Fn() -> bool,
) -> Result<Rc<[OsmPoi]>, String> {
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

    let (postpass_sql, overpass_ql, bounds, route_pts) = match scope {
        PoiSearchScope::Corridor { route, radius_m } => {
            let route_points = route.points.as_slice();
            let bounds = route_bounds_padded(route_points, *radius_m)
                .ok_or_else(|| "Route is too short to search.".to_owned())?;
            (
                build_postpass_corridor_query(requested_categories, route_points, *radius_m),
                build_overpass_corridor_query(requested_categories, route_points, *radius_m),
                bounds,
                Some(route_points),
            )
        }
        PoiSearchScope::Viewport { bounds, route } => (
            build_postpass_bbox_query(requested_categories, *bounds),
            build_overpass_bbox_query(requested_categories, *bounds),
            *bounds,
            route.as_ref().map(|route| route.points.as_slice()),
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
        if !postpass && !on_fallback() {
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
        let Ok((mut pois, raw_count)) = parse(&text, requested_categories, route_pts) else {
            continue;
        };
        // Both polygon centres and simplified route segments can put a marker
        // outside the actual search. Check against the original route.
        pois.retain(|p| within_radius(p, radius));
        let capped = raw_count >= POI_QUERY_LIMIT;
        if pois.is_empty() && (capped || (!postpass && endpoint != OVERPASS_PRIVATE_COFFEE)) {
            // A truncated box or an extract outside its coverage cannot prove absence.
            continue;
        }
        let pois_rc: Rc<[OsmPoi]> = Rc::from(pois);
        POI_CACHE.with(|c| {
            c.borrow_mut().insert(
                geo_key,
                radius,
                requested_categories,
                capped,
                js_sys::Date::now(),
                Rc::clone(&pois_rc),
            )
        });
        return Ok(pois_rc);
    }

    if rate_limited {
        Err("POI searches are temporarily rate limited. Wait a minute and try again.".to_owned())
    } else {
        Err("Couldn’t load OpenStreetMap places. Try a smaller area, fewer categories or retry later.".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::sample_route;
    use super::*;
    #[test]
    fn simplification_preserves_bends_or_pads_the_query() {
        let mut points = sample_route().points;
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
        let key = |route: Option<&ComputedRoute>| {
            scope_cache_key(&PoiSearchScope::Viewport {
                bounds,
                route: route.cloned().map(Arc::new),
            })
        };
        let mut route = sample_route();
        let original = key(Some(&route));
        assert_ne!(original, key(None));
        route.points[1].lon += 0.001;
        let edited = key(Some(&route));
        assert_ne!(original, edited);
        route.points[1].cum_dist_m += 10.0;
        assert_ne!(edited, key(Some(&route)));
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
        assert!(ql.contains(r#"nw["shop"="bicycle"];"#));
        // Merged amenity clause combines Bike repair/air + Water drinking_water into one scan
        assert!(ql.contains(
            r#"nw["amenity"~"^(bicycle_repair_station|compressed_air|drinking_water)$"];"#
        ));
        assert!(ql.contains("out tags center qt 300;"));
        assert!(!ql.contains("nwr["));

        let route = sample_route();
        let cql =
            build_overpass_corridor_query(&[PoiCategory::Lodging], &route.points, 500).unwrap();
        assert!(cql.contains(r#"nw["tourism"~"^(hotel|guest_house|hostel|motel|camp_site|alpine_hut|wilderness_hut)$"]"#));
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

        let route = sample_route();
        let csql =
            build_postpass_corridor_query(&[PoiCategory::Lodging], &route.points, 500).unwrap();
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

        let route = sample_route();
        let (pois, _) = parse_postpass_response(
            raw,
            &[PoiCategory::Bike, PoiCategory::FoodShop, PoiCategory::Water],
            Some(&route.points),
        )
        .unwrap();

        // Contradictory drinking_water=no filtered out, duplicate node/101 deduplicated
        assert_eq!(pois.len(), 2);
        // Rewe sits at midpoint of segment [50.00 -> 50.05], so segment projection gives ~2780 m and ~0 m off-route!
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
    fn continental_mirror_routing_selects_matching_extract_or_global_only() {
        let berlin = MapBounds {
            south: 52.4,
            west: 13.3,
            north: 52.6,
            east: 13.5,
        };
        assert_eq!(
            dresel_regional_endpoint(berlin),
            Some(OVERPASS_DRESEL_EUROPE)
        );

        let nyc = MapBounds {
            south: 40.7,
            west: -74.05,
            north: 40.8,
            east: -73.9,
        };
        assert_eq!(dresel_regional_endpoint(nyc), Some(OVERPASS_DRESEL_NA));

        let tokyo = MapBounds {
            south: 35.6,
            west: 139.6,
            north: 35.8,
            east: 139.8,
        };
        assert_eq!(dresel_regional_endpoint(tokyo), Some(OVERPASS_DRESEL_AS));

        let sydney = MapBounds {
            south: -33.9,
            west: 151.1,
            north: -33.8,
            east: 151.3,
        };
        assert_eq!(dresel_regional_endpoint(sydney), Some(OVERPASS_DRESEL_OC));

        // Mid-Atlantic bbox skips regional mirror and uses global fallbacks directly
        let ocean = MapBounds {
            south: 30.0,
            west: -40.0,
            north: 31.0,
            east: -39.0,
        };
        assert_eq!(dresel_regional_endpoint(ocean), None);
        let endpoints = overpass_endpoints_for_bounds(ocean);
        assert_eq!(endpoints, vec![OVERPASS_PRIVATE_COFFEE]);
    }

    #[test]
    fn poi_cache_reuses_exact_and_non_capped_supersets_and_respects_ttl() {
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
            false,
            1_000.0,
            Rc::from(sample_pois.clone()),
        );

        // Narrowing categories & radius on a non-capped entry hits cache and filters locally
        let narrowed = cache
            .lookup(&geo, Some(250), &[PoiCategory::Bike], 2_000.0)
            .expect("expected superset cache hit");
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].id, "node/1");

        // Requesting wider radius or extra category misses cache
        assert!(
            cache
                .lookup(&geo, Some(2000), &[PoiCategory::Bike], 2_000.0)
                .is_none()
        );
        assert!(
            cache
                .lookup(&geo, Some(500), &[PoiCategory::Cafe], 2_000.0)
                .is_none()
        );

        // Expired entry misses cache
        assert!(
            cache
                .lookup(
                    &geo,
                    Some(1000),
                    &[PoiCategory::Bike, PoiCategory::Water],
                    1_000.0 + POI_CACHE_TTL_MS + 1.0
                )
                .is_none()
        );

        // Capped entry only matches exact query, never narrowed subsets
        cache.insert(
            geo.clone(),
            Some(1000),
            &[PoiCategory::Bike, PoiCategory::Water],
            true,
            10_000.0,
            Rc::from(sample_pois),
        );
        assert!(
            cache
                .lookup(
                    &geo,
                    Some(1000),
                    &[PoiCategory::Bike, PoiCategory::Water],
                    11_000.0
                )
                .is_some()
        );
        assert!(
            cache
                .lookup(&geo, Some(1000), &[PoiCategory::Bike], 11_000.0)
                .is_none()
        );
    }

    #[test]
    fn parse_overpass_handles_nodes_ways_dedup_and_route_projection() {
        let raw = r#"{
          "elements": [
            {
              "type": "node", "id": 101, "lat": 50.05, "lon": 8.681,
              "tags": {
                "name": "Radhaus Mitte",
                "shop": "bicycle",
                "opening_hours": "Mo-Fr 09:00-18:00",
                "website": "radhaus.example.de",
                "service:bicycle:pump": "yes"
              }
            },
            {
              "type": "node", "id": 101, "lat": 50.05, "lon": 8.681,
              "tags": { "name": "Duplicate", "shop": "bicycle" }
            },
            {
              "type": "way", "id": 202, "center": { "lat": 50.01, "lon": 8.68 },
              "tags": {
                "name": "Rewe City",
                "shop": "supermarket",
                "phone": "+49 69 12345"
              }
            },
            {
              "type": "node", "id": 303, "lat": 50.09, "lon": 8.68,
              "tags": { "amenity": "drinking_water", "fee": "no" }
            }
          ]
        }"#;

        let route = sample_route();
        let (pois, _) = parse_overpass_response(
            raw,
            &[PoiCategory::Bike, PoiCategory::FoodShop, PoiCategory::Water],
            Some(&route.points),
        )
        .unwrap();

        assert_eq!(pois.len(), 3);
        // Sorted by route_dist_m: Rewe (50.01) -> Radhaus (50.05) -> Drinking water (50.09)
        assert_eq!(pois[0].name, "Rewe City");
        assert_eq!(pois[0].category, PoiCategory::FoodShop);
        assert_eq!(pois[0].phone.as_deref(), Some("+49 69 12345"));

        assert_eq!(pois[1].name, "Radhaus Mitte");
        assert_eq!(pois[1].category, PoiCategory::Bike);
        assert_eq!(
            pois[1].website.as_deref(),
            Some("https://radhaus.example.de")
        );
        assert!(pois[1].detail.as_deref().unwrap().contains("pump"));
        assert!(pois[1].off_route_m.unwrap() < 150.0);

        assert_eq!(pois[2].category, PoiCategory::Water);
        assert!(pois[2].name.to_ascii_lowercase().contains("drinking water"));
    }

    #[test]
    fn drinking_water_excludes_unknown_conditional_and_contradictory_tags() {
        use serde_json::json;
        for (tags, potable) in [
            (json!({"man_made":"water_tap"}), false),
            (
                json!({"man_made":"water_tap","drinking_water":"conditional"}),
                false,
            ),
            (
                json!({"amenity":"drinking_water","drinking_water":"no"}),
                false,
            ),
            (json!({"natural":"spring","drinking_water":"boil"}), false),
            (json!({"man_made":"water_tap","drinking_water":"yes"}), true),
            (json!({"amenity":"drinking_water"}), true),
            (json!({"natural":"spring","drinking_water":"yes"}), true),
        ] {
            let parsed: OsmTags = serde_json::from_value(tags.clone()).unwrap();
            let category = classify_osm_tags(&parsed, &[PoiCategory::Water]);
            assert_eq!(category.is_some(), potable, "{tags}");
        }
        let query =
            build_overpass_corridor_query(&[PoiCategory::Water], &sample_route().points, 250)
                .unwrap();
        assert!(query.contains(r#"["man_made"="water_tap"]["drinking_water"="yes"]"#));
    }

    #[test]
    fn overpass_distinguishes_empty_results_from_provider_failures() {
        for raw in [
            "<html>Service unavailable</html>",
            r#"{"remark":"runtime error: timeout","elements":[]}"#,
            r#"{"error":"unavailable"}"#,
            r#"{"elements":[{}]}"#,
        ] {
            assert!(parse_overpass_response(raw, &[], None).is_err());
        }
        assert!(
            parse_overpass_response(r#"{"elements":[]}"#, &[], None)
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn sanitize_http_url_rejects_non_http_schemes_and_allows_http_or_domains() {
        assert_eq!(sanitize_http_url("https://example.org/path"), Some("https://example.org/path".into()));
        assert_eq!(sanitize_http_url("http://example.org"), Some("http://example.org".into()));
        assert_eq!(sanitize_http_url("radhaus.example.de"), Some("https://radhaus.example.de".into()));
        assert_eq!(sanitize_http_url("mailto:user@example.org"), None);
        assert_eq!(sanitize_http_url("javascript:alert('x.y')"), None);
        assert_eq!(sanitize_http_url("data:text/html,a.b"), None);
        assert_eq!(sanitize_http_url("ftp://files.example.org/a"), None);
        assert_eq!(sanitize_http_url("//evil.example.org/a.js"), None);
        assert_eq!(sanitize_http_url("not a url.com"), None);
        assert_eq!(sanitize_http_url(""), None);
    }

    #[test]
    fn sanitize_strict_http_url_requires_explicit_http_scheme() {
        assert_eq!(
            sanitize_strict_http_url("https://example.org/photo.jpg"),
            Some("https://example.org/photo.jpg".into())
        );
        assert_eq!(
            sanitize_strict_http_url("HTTP://example.org/photo.jpg"),
            Some("HTTP://example.org/photo.jpg".into())
        );
        assert_eq!(sanitize_strict_http_url("missing.jpg"), None);
        assert_eq!(sanitize_strict_http_url("radhaus.example.de"), None);
        assert_eq!(sanitize_strict_http_url("//evil.example.org/a.jpg"), None);
        assert_eq!(sanitize_strict_http_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_strict_http_url("https://example.org/has space"), None);
        assert_eq!(sanitize_strict_http_url(""), None);
    }
}

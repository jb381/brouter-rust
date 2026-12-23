//! Canonical OSM tag classification, schema fingerprinting, detail extraction, and URL sanitization.
//!
//! Used identically by PBF ingestion (`brouter-map-creator`), the server index (`brouter-server`),
//! and live Postpass/Overpass response parsers (`brouter-ui`).

use std::collections::HashMap;

use crate::geometry::project_onto_route;
use crate::model::{
    OsmId, OsmPoi, POI_FLAG_FREE, POI_FLAG_PUMP, POI_FLAG_REPAIR, PoiCategory, PoiRecord,
    RouteSample,
};

/// Monotonic schema version encoded into `.bpoi` headers and manifests.
pub const CLASSIFICATION_SCHEMA_VERSION: u32 = 1;

/// Borrowed tag lookup abstraction avoiding JSON allocations during PBF streaming.
pub trait TagLookup {
    fn get_tag(&self, key: &str) -> Option<&str>;
}

impl TagLookup for [(String, String)] {
    #[inline]
    fn get_tag(&self, key: &str) -> Option<&str> {
        self.iter()
            .find_map(|(k, v)| (k == key).then_some(v.as_str()))
    }
}

impl TagLookup for Vec<(String, String)> {
    #[inline]
    fn get_tag(&self, key: &str) -> Option<&str> {
        self.as_slice().get_tag(key)
    }
}

impl TagLookup for [(&str, &str)] {
    #[inline]
    fn get_tag(&self, key: &str) -> Option<&str> {
        self.iter().find_map(|&(k, v)| (k == key).then_some(v))
    }
}

impl TagLookup for HashMap<String, String> {
    #[inline]
    fn get_tag(&self, key: &str) -> Option<&str> {
        self.get(key).map(String::as_str)
    }
}

/// Static OSM `(key, value)` pairs belonging to `category`.
pub const fn tags_for(category: PoiCategory) -> &'static [(&'static str, &'static str)] {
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

/// Returns `true` when matching `(key, _)` requires an explicit `drinking_water=yes` tag.
pub const fn needs_potable_tag(key: &str) -> bool {
    matches!(key.as_bytes(), b"man_made" | b"natural")
}

/// Deterministic 64-bit FNV-1a fingerprint over the canonical classification schema,
/// potable-water policy, element-type policy, and polygon representative-point policy.
///
/// Never uses `DefaultHasher`; stable across Rust versions, platforms, and WASM targets.
pub const fn classification_schema_fingerprint() -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    const fn mix_bytes(mut h: u64, bytes: &[u8]) -> u64 {
        let mut i = 0;
        while i < bytes.len() {
            h ^= bytes[i] as u64;
            h = h.wrapping_mul(FNV_PRIME);
            i += 1;
        }
        h
    }

    let mut h = FNV_OFFSET;
    h = mix_bytes(h, b"brouter-pois:schema:v1:elements=NWR:polygon=interior_point");
    h = mix_bytes(h, &CLASSIFICATION_SCHEMA_VERSION.to_le_bytes());

    let mut ci = 0;
    while ci < PoiCategory::ALL.len() {
        let cat = PoiCategory::ALL[ci];
        h = mix_bytes(h, b"\nCAT:");
        h = mix_bytes(h, cat.id().as_bytes());
        let tags = tags_for(cat);
        let mut ti = 0;
        while ti < tags.len() {
            let (k, v) = tags[ti];
            h = mix_bytes(h, b"|");
            h = mix_bytes(h, k.as_bytes());
            h = mix_bytes(h, b"=");
            h = mix_bytes(h, v.as_bytes());
            if needs_potable_tag(k) {
                h = mix_bytes(h, b"&drinking_water=yes");
            }
            ti += 1;
        }
        ci += 1;
    }
    h
}

/// Formats [`classification_schema_fingerprint`] as a canonical 16-char lowercase hex string.
pub fn schema_fingerprint_hex() -> String {
    format!("{:016x}", classification_schema_fingerprint())
}

/// Classifies an OSM object's tags against the canonical category table (and optional filter).
pub fn classify_tags<T: TagLookup + ?Sized>(
    tags: &T,
    allowed: &[PoiCategory],
) -> Option<PoiCategory> {
    let get = |k: &str| tags.get_tag(k).unwrap_or("");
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

/// Extracts compact detail text and attribute flags from OSM tags.
pub fn extract_poi_detail_and_flags<T: TagLookup + ?Sized>(tags: &T) -> (Option<String>, u16) {
    let get = |k: &str| tags.get_tag(k).map(str::trim).filter(|s| !s.is_empty());
    let mut parts = Vec::new();
    let mut flags = 0u16;

    for key in ["shop", "tourism", "amenity", "railway", "man_made", "natural"] {
        if let Some(val) = get(key) {
            parts.push(val.replace('_', " "));
            break;
        }
    }
    if get("service:bicycle:pump") == Some("yes") {
        parts.push("pump".to_owned());
        flags |= POI_FLAG_PUMP;
    }
    if get("service:bicycle:tools") == Some("yes") || get("service:bicycle:repair") == Some("yes") {
        parts.push("repair".to_owned());
        flags |= POI_FLAG_REPAIR;
    }
    if get("fee") == Some("no") {
        parts.push("free".to_owned());
        flags |= POI_FLAG_FREE;
    }

    let detail = (!parts.is_empty()).then(|| parts.join(" · "));
    (detail, flags)
}

/// Strict HTTP(S) URL sanitizer requiring an explicit `http://` or `https://` scheme.
pub fn sanitize_strict_http_url(raw: &str) -> Option<String> {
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

/// Sanitizes an OSM `website` / `contact:website` tag, prepending `https://` to bare domains
/// while rejecting non-HTTP schemes (`javascript:`, `data:`, `mailto:`, `ftp:`, protocol-relative).
pub fn sanitize_http_url(raw: &str) -> Option<String> {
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

/// Extracts a persistent [`PoiRecord`] from an OSM primitive's coordinates and tags.
///
/// Returns `None` if coordinates are invalid/out-of-range or tags do not match any category in
/// `allowed` (empty `allowed` accepts all 7 categories).
pub fn extract_poi_record<T: TagLookup + ?Sized>(
    osm_id: OsmId,
    lat: f64,
    lon: f64,
    tags: &T,
    allowed: &[PoiCategory],
) -> Option<PoiRecord> {
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        return None;
    }
    let category = classify_tags(tags, allowed)?;

    let get_tag = |k: &str| {
        tags.get_tag(k)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let (detail, flags) = extract_poi_detail_and_flags(tags);
    let name = get_tag("name")
        .or_else(|| get_tag("brand"))
        .or_else(|| get_tag("operator"));
    let website = get_tag("website")
        .or_else(|| get_tag("contact:website"))
        .and_then(|u| sanitize_http_url(&u));
    let phone = get_tag("phone").or_else(|| get_tag("contact:phone"));
    let opening_hours = get_tag("opening_hours");

    let lon_micro = (lon * 1_000_000.0).round().clamp(-180_000_000.0, 180_000_000.0) as i32;
    let lat_micro = (lat * 1_000_000.0).round().clamp(-90_000_000.0, 90_000_000.0) as i32;

    Some(PoiRecord {
        osm_id,
        lon_micro,
        lat_micro,
        category,
        flags,
        name,
        detail,
        opening_hours,
        website,
        phone,
    })
}

/// Converts a persistent [`PoiRecord`] into a query-facing [`OsmPoi`], computing optional route
/// projection and synthesizing a fallback display name if `record.name` is absent.
pub fn materialize_osm_poi(record: &PoiRecord, route_points: Option<&[RouteSample]>) -> OsmPoi {
    let lat = record.lat();
    let lon = record.lon();
    let (route_dist_m, off_route_m) = route_points
        .and_then(|pts| project_onto_route(pts, lon, lat))
        .map_or((None, None), |p| (Some(p.cum_dist_m), Some(p.off_route_m)));

    OsmPoi {
        id: record.osm_id.key(),
        category: record.category,
        name: record.display_name(),
        lat,
        lon,
        detail: record.detail.clone(),
        opening_hours: record.opening_hours.clone(),
        website: record.website.clone(),
        phone: record.phone.clone(),
        osm_url: record.osm_id.osm_url(),
        route_dist_m,
        off_route_m,
    }
}

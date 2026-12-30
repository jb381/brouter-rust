//! HTTP API client & DTOs communicating with `brouter-server`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use brouter_core::OsmTrack;
use brouter_core::climbs::{Climb, detect_climbs};
pub use brouter_expressions::{ParamType, ProfileParamMeta};
pub(crate) use brouter_util::is_valid_lon_lat;
use brouter_util::RawCoord;
use gloo_net::http::Request;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProfileSummary {
    pub name: String,
    pub valid_for_bikes: bool,
    pub valid_for_cars: bool,
    pub valid_for_foot: bool,
    pub params: Vec<ProfileParamMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentInfo {
    pub name: String,
    pub min_lon: i32,
    pub min_lat: i32,
    pub max_lon: i32,
    pub max_lat: i32,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerVersionInfo {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub git_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaypointPt {
    pub lon: f64,
    pub lat: f64,
    #[serde(default)]
    pub direct: bool,
}

impl WaypointPt {
    pub fn new(lon: f64, lat: f64) -> Self {
        Self {
            lon,
            lat,
            direct: false,
        }
    }
}

/// Reverses waypoint order while preserving outgoing `direct` leg flags on their corresponding
/// reversed legs (so `A,d -> B -> C` reverses to `C -> B,d -> A` and the terminal point never keeps `direct`).
pub fn reverse_waypoints(wpts: &mut [WaypointPt]) {
    if wpts.len() < 2 {
        if let Some(only) = wpts.first_mut() {
            only.direct = false;
        }
        return;
    }
    let leg_flags: Vec<bool> = wpts[..wpts.len() - 1].iter().map(|w| w.direct).collect();
    wpts.reverse();
    let n_legs = leg_flags.len();
    for (i, wp) in wpts.iter_mut().enumerate() {
        wp.direct = if i < n_legs {
            leg_flags[n_legs - 1 - i]
        } else {
            false
        };
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NogoCircle {
    pub lon: f64,
    pub lat: f64,
    pub radius: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NogoPolygon {
    pub points: Vec<(f64, f64)>, // (lon, lat)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagShare {
    pub label: String,
    pub distance_m: i32,
    pub percent: f64,
    pub color: Cow<'static, str>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutePoint {
    pub lon: f64,
    pub lat: f64,
    pub ele: Option<f64>,
    pub cum_dist_m: f64,
    pub grade_pct: f64,
}

/// Classic BRouter-web slope color ramp (green downhill -> blue flat -> yellow/orange/red climb).
pub const SLOPE_PALETTE: [&str; 6] = [
    "#15803d", "#22c55e", "#2563eb", "#eab308", "#f97316", "#dc2626",
];

/// Returns the palette index (`0..6`) in [`SLOPE_PALETTE`] for `grade_pct`.
#[inline]
pub fn slope_color_idx(grade_pct: f64) -> u8 {
    if grade_pct <= -6.0 {
        0
    } else if grade_pct <= -2.0 {
        1
    } else if grade_pct < 2.0 {
        2
    } else if grade_pct < 5.0 {
        3
    } else if grade_pct < 8.0 {
        4
    } else {
        5
    }
}

/// Classic BRouter-web slope color ramp (green downhill -> blue flat -> yellow/orange/red climb).
pub fn slope_color(grade_pct: f64) -> &'static str {
    SLOPE_PALETTE[slope_color_idx(grade_pct) as usize]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputedRoute {
    pub distance_m: i32,
    pub filtered_ascend_m: i32,
    pub total_time_s: i32,
    /// Geographic bounding box `(west, south, east, north)` for `fitGeoBounds`.
    pub bounds: Option<(f64, f64, f64, f64)>,
    /// Flat `[lat0, lon0, lat1, lon1, ...]` vertices for downsampled slope runs (zero-JSON JS transfer).
    pub slope_lat_lon: Vec<f64>,
    /// Palette index (`0..6` in [`SLOPE_PALETTE`]) per contiguous slope run.
    pub slope_run_colors: Vec<u8>,
    /// Vertex count per contiguous slope run (sums to `slope_lat_lon.len() / 2`).
    pub slope_run_counts: Vec<u32>,
    pub points: Vec<RoutePoint>,
    pub climbs: Vec<Climb>,
    pub message_rows: Vec<Vec<String>>,
    pub highway_breakdown: Vec<TagShare>,
    pub surface_breakdown: Vec<TagShare>,
}

impl ComputedRoute {
    /// Returns the route's geographic bounds `(west, south, east, north)`.
    pub fn geo_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        self.bounds
            .or_else(|| compute_geo_bounds(self.points.iter().map(|p| (p.lon, p.lat))))
    }
}

/// Computes `(west, south, east, north)` bounding box over at least 2 `(lon, lat)` points.
pub(crate) fn compute_geo_bounds(
    coords: impl IntoIterator<Item = (f64, f64)>,
) -> Option<(f64, f64, f64, f64)> {
    let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut count = 0usize;
    for (lon, lat) in coords {
        west = west.min(lon);
        east = east.max(lon);
        south = south.min(lat);
        north = north.max(lat);
        count += 1;
    }
    (count >= 2).then_some((west, south, east, north))
}

/// Returns evenly strided indices covering `0..len` (at most `~max_samples` points),
/// always including `len - 1` when `len > 0`.
pub(crate) fn strided_indices(len: usize, max_samples: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let step = (len / max_samples.max(1)).max(1);
    let mut out: Vec<usize> = (0..len).step_by(step).collect();
    if *out.last().unwrap() != len - 1 {
        out.push(len - 1);
    }
    out
}

/// Downsamples a slice into flat `[lat0, lon0, lat1, lon1, ...]` pairs via [`strided_indices`]
/// for zero-JSON `Float64Array` transfer to Leaflet.
pub(crate) fn downsample_flat_lat_lon<T>(
    items: &[T],
    max_samples: usize,
    mut coord: impl FnMut(&T) -> (f64, f64),
) -> Vec<f64> {
    let indices = strided_indices(items.len(), max_samples);
    let mut out = Vec::with_capacity(indices.len() * 2);
    for i in indices {
        let (lat, lon) = coord(&items[i]);
        out.push(lat);
        out.push(lon);
    }
    out
}

pub(crate) fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn join_nogos(nogos: &[NogoCircle], sep: &str) -> Option<String> {
    if nogos.is_empty() {
        return None;
    }
    Some(
        nogos
            .iter()
            .map(|n| format!("{:.6},{:.6},{:.0}", n.lon, n.lat, n.radius))
            .collect::<Vec<_>>()
            .join(sep),
    )
}

fn join_polygons(polygons: &[NogoPolygon], sep: &str) -> Option<String> {
    let valid: Vec<String> = polygons
        .iter()
        .filter(|p| p.points.len() >= 3)
        .map(|p| {
            p.points
                .iter()
                .map(|&(lon, lat)| format!("{lon:.6},{lat:.6}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    if valid.is_empty() {
        None
    } else {
        Some(valid.join(sep))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_route_url(
    waypoints: &[WaypointPt],
    nogos: &[NogoCircle],
    nogo_polygons: &[NogoPolygon],
    profile: &str,
    overrides: &HashMap<String, String>,
    alternative_idx: u8,
    format: &str,
    default_timode: i32,
) -> String {
    let lonlats: Vec<String> = waypoints
        .iter()
        .map(|w| format!("{:.6},{:.6}", w.lon, w.lat))
        .collect();
    // Respect explicit `turnInstructionMode` override from Profile Parameters
    let effective_timode = if default_timode > 0 {
        overrides
            .get("turnInstructionMode")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(default_timode)
    } else {
        default_timode
    };
    let mut url = format!(
        "/brouter?lonlats={}&profile={}&alternativeidx={}&format={}&timode={}",
        lonlats.join("|"),
        encode_uri_component(profile),
        alternative_idx,
        encode_uri_component(format),
        effective_timode,
    );
    let straight_indices: Vec<String> = waypoints
        .iter()
        .enumerate()
        .take(waypoints.len().saturating_sub(1))
        .filter(|(_, w)| w.direct)
        .map(|(i, _)| i.to_string())
        .collect();
    if !straight_indices.is_empty() {
        url.push_str("&straight=");
        url.push_str(&straight_indices.join(","));
    }
    if let Some(nogos_str) = join_nogos(nogos, "|") {
        url.push_str("&nogos=");
        url.push_str(&nogos_str);
    }
    if let Some(polys_str) = join_polygons(nogo_polygons, "|") {
        url.push_str("&polygons=");
        url.push_str(&polys_str);
    }
    let mut sorted_keys: Vec<&String> = overrides.keys().collect();
    sorted_keys.sort();
    for k in sorted_keys {
        if k == "turnInstructionMode" {
            continue;
        }
        let v = &overrides[k];
        url.push_str(&format!(
            "&profile:{}={}",
            encode_uri_component(k),
            encode_uri_component(v)
        ));
    }
    url
}

/// Routes with a shorter longest leg finish quickly enough without a preview.
const PREVIEW_MIN_LEG_M: f64 = 50_000.0;
/// Engine setting for the second, exact search pass. Negative values skip that pass.
const SECOND_PASS_KEY: &str = "pass2coefficient";

/// Profile overrides that make the engine stop after its fast first pass, or `None` when the
/// route is too short to need a preview. The first pass alone takes a fraction of the time and
/// finds a similar, but not always the best, route.
pub fn preview_overrides(
    waypoints: &[WaypointPt],
    overrides: &HashMap<String, String>,
    alternative_idx: u8,
) -> Option<HashMap<String, String>> {
    let has_long_leg = waypoints.windows(2).any(|leg| {
        !leg[0].direct
            && haversine_m(leg[0].lon, leg[0].lat, leg[1].lon, leg[1].lat) >= PREVIEW_MIN_LEG_M
    });
    if alternative_idx != 0 || !has_long_leg || overrides.contains_key(SECOND_PASS_KEY) {
        return None;
    }
    let mut preview = overrides.clone();
    preview.insert(SECOND_PASS_KEY.to_owned(), "-1".to_owned());
    Some(preview)
}

/// Appends user-pinned POIs in BRouter's `pois=lon,lat,name|...` wire format so GPX/GeoJSON/KML
/// exports include them as named waypoints.
pub fn append_pois_to_url(mut url: String, pois: &[crate::enrichment::PinnedPoi]) -> String {
    if pois.is_empty() {
        return url;
    }
    let encoded_parts: Vec<String> = pois
        .iter()
        .map(|p| {
            format!(
                "{:.6},{:.6},{}",
                p.lon,
                p.lat,
                encode_uri_component(&p.sanitized_wire_name())
            )
        })
        .collect();
    url.push_str("&pois=");
    url.push_str(&encoded_parts.join("|"));
    url
}

/// Builds a server-side roundtrip (`engineMode=4`) request URL.
#[allow(clippy::too_many_arguments)]
pub fn build_roundtrip_url(
    start: &WaypointPt,
    radius_km: f64,
    direction_deg: f64,
    loop_points: usize,
    nogos: &[NogoCircle],
    nogo_polygons: &[NogoPolygon],
    profile: &str,
    overrides: &HashMap<String, String>,
    alternative_idx: u8,
) -> String {
    let mut url = build_route_url(
        std::slice::from_ref(start),
        nogos,
        nogo_polygons,
        profile,
        overrides,
        alternative_idx,
        "geojson",
        0,
    );
    url.push_str(&format!(
        "&engineMode=4&exportWaypoints=1&roundtripDistance={:.0}&roundtripDirection={:.1}&roundtripPoints={}",
        radius_km.clamp(0.1, 100.0) * 1000.0,
        direction_deg,
        loop_points.clamp(3, 12),
    ));
    url
}

/// Triggers a client-side file download via a temporary Blob URL.
pub fn trigger_blob_download(filename: &str, mime_type: &str, content: &str) {
    use wasm_bindgen::JsCast;

    let parts = js_sys::Array::of1(&wasm_bindgen::JsValue::from_str(content));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime_type);
    let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&parts, &opts) else {
        return;
    };
    let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) else {
        return;
    };
    if let Some(doc) = web_sys::window().and_then(|win| win.document())
        && let Ok(el) = doc.create_element("a")
        && let Ok(anchor) = el.dyn_into::<web_sys::HtmlAnchorElement>()
    {
        anchor.set_href(&url);
        anchor.set_download(filename);
        anchor.click();
    }
    // Let the browser start reading the download before releasing the Blob.
    leptos::prelude::set_timeout(
        move || {
            let _ = web_sys::Url::revoke_object_url(&url);
        },
        std::time::Duration::from_secs(30),
    );
}

/// Reads `(lon, lat)` from a pasted position or from a map link that contains one.
pub fn parse_lat_lon_query(input: &str) -> Option<(f64, f64)> {
    position_from_text(input).or_else(|| position_from_link(input.trim()))
}

#[derive(Clone, Copy, PartialEq)]
enum CoordToken {
    Number(f64),
    /// 0 for degrees, 1 for minutes, 2 for seconds.
    Unit(usize),
    Compass(char),
    Separator,
}

/// Splits a written position into tokens and tells whether a number has decimals.
/// Anything that does not belong in a position, such as a word, gives `None`.
fn coord_tokens(text: &str) -> Option<(Vec<CoordToken>, bool)> {
    let chars: Vec<char> = text.chars().collect();
    // "50,1109" has a decimal comma, "12,14" may be two house numbers.
    let min_decimals = match text {
        _ if text.contains('.') => usize::MAX,
        _ if text.contains(['°', 'º', '˚']) => 1,
        _ => 4,
    };
    let decimal_comma = |i: usize| {
        let decimals = chars[i + 1..].iter().take_while(|c| c.is_ascii_digit());
        chars[i] == ',' && decimals.count() >= min_decimals
    };

    let mut tokens = Vec::new();
    let mut has_decimals = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        tokens.push(match c {
            '0'..='9' | '.' | '+' | '-' | '−' => {
                if matches!(c, '+' | '-' | '−') && i > 1 && chars[i - 2].is_ascii_digit() {
                    return None; // A range such as "12-14".
                }
                let mut number = String::from(if c == '−' { '-' } else { c });
                while i < chars.len()
                    && (chars[i].is_ascii_digit()
                        || chars[i] == '.'
                        || (!number.contains('.') && decimal_comma(i)))
                {
                    number.push(if chars[i] == ',' { '.' } else { chars[i] });
                    i += 1;
                }
                has_decimals |= number.contains('.');
                CoordToken::Number(number.parse().ok()?)
            }
            '°' | 'º' | '˚' => CoordToken::Unit(0),
            '\'' | '′' | '’' | '‘' | '´' if chars.get(i) == Some(&c) => {
                i += 1;
                CoordToken::Unit(2)
            }
            '\'' | '′' | '’' | '‘' | '´' => CoordToken::Unit(1),
            '"' | '″' | '”' | '“' => CoordToken::Unit(2),
            ',' | ';' => CoordToken::Separator,
            _ if c.is_whitespace() => continue,
            _ => match c.to_ascii_uppercase() {
                'O' => CoordToken::Compass('E'), // German "Ost"
                c @ ('N' | 'S' | 'E' | 'W') => CoordToken::Compass(c),
                _ => return None,
            },
        });
    }
    Some((tokens, has_decimals))
}

/// Reads one half of a position: degrees, optional minutes and seconds, optional compass letter.
fn coord_degrees(tokens: &[CoordToken]) -> Option<(f64, Option<char>)> {
    use CoordToken::*;
    let (letter, mut rest) = match tokens {
        [Compass(c), rest @ ..] | [rest @ .., Compass(c)] => (Some(*c), rest),
        _ => (None, tokens),
    };
    let Some(Number(degrees)) = rest.first() else {
        return None;
    };
    let mut size = degrees.abs();
    let mut last = *degrees;
    let mut count = 0;
    while let [Number(n), tail @ ..] = rest {
        if count > 0 {
            if count > 2 || last.fract() != 0.0 || !(0.0..60.0).contains(n) {
                return None;
            }
            size += n / [1.0, 60.0, 3600.0][count];
        }
        last = *n;
        rest = match tail {
            [Unit(unit), tail @ ..] if *unit == count => tail,
            _ => tail,
        };
        count += 1;
    }
    let minus = degrees.is_sign_negative();
    // "12 14" may be house numbers, and "-8.6 W" could mean either side.
    let marked = letter.is_some() || tokens.contains(&Unit(0));
    let unclear = count > 1 && !marked && last.fract() == 0.0;
    if !rest.is_empty() || unclear || (minus && letter.is_some()) {
        return None;
    }
    let negative = minus || matches!(letter, Some('S' | 'W'));
    Some((if negative { -size } else { size }, letter))
}

fn position_from_text(input: &str) -> Option<(f64, f64)> {
    use CoordToken::*;
    let text = input.trim().trim_matches(['(', ')', '[', ']']);
    if text.chars().count() > 100 {
        return None;
    }
    let (tokens, has_decimals) = coord_tokens(text)?;
    let letters: Vec<usize> = (0..tokens.len())
        .filter(|&i| matches!(tokens[i], Compass(_)))
        .collect();
    let separator = tokens.iter().position(|t| *t == Separator);
    // "50 8" may be house numbers, "N7, E5" roads.
    let plain_list = separator.is_some() && letters.is_empty();
    if !has_decimals && !tokens.contains(&Unit(0)) && !plain_list {
        return None;
    }
    let (first, second) = if let Some(i) = separator {
        (&tokens[..i], &tokens[i + 1..])
    } else if let [a, b] = letters[..] {
        tokens.split_at(if a == 0 { b } else { a + 1 })
    } else if let Some(i) = tokens
        .windows(2)
        .rposition(|t| matches!(t, [Number(_), Unit(0)]))
    {
        tokens.split_at(i)
    } else if letters.is_empty() {
        tokens.split_at(1)
    } else {
        return None; // "50.1 S 8.6" does not say which number is south.
    };
    let (first, second) = (coord_degrees(first)?, coord_degrees(second)?);
    let (lat, lon) = match (first.1, second.1) {
        (None | Some('N' | 'S'), None | Some('E' | 'W')) => (first.0, second.0),
        (None | Some('E' | 'W'), None | Some('N' | 'S')) => (second.0, first.0),
        _ => return None,
    };
    is_valid_lon_lat(lon, lat).then_some((lon, lat))
}

fn position_from_link(link: &str) -> Option<(f64, f64)> {
    // A shared route is not a place.
    if link.contains("lonlats=") {
        return None;
    }
    // Decoded after the split: an address may contain an encoded "/" or "&".
    let parts: Vec<String> = link
        .split(['?', '&', '#', '/'])
        .map(|part| decode_uri_component(&part.replace('+', " ")))
        .collect();
    let value = |key: &str| parts.iter().find_map(|part| part.strip_prefix(key));
    let position = |lat: &str, lon: &str| {
        let (lat, lon) = (lat.trim().parse().ok()?, lon.trim().parse().ok()?);
        is_valid_lon_lat(lon, lat).then_some((lon, lat))
    };
    let start_of_list = |list: &str| {
        let mut fields = list.split([',', ';']);
        position(fields.next()?, fields.next()?)
    };
    let named = |key| position_from_text(value(key)?.trim_start_matches("loc:").split('(').next()?);
    let is_route = link.contains("/dir/") || link.contains("/directions");

    // Google Maps writes the place as "!3d50.1109!4d8.6821".
    parts
        .iter()
        .find_map(|part| {
            let (lat, rest) = part.split_once("!3d")?.1.split_once("!4d")?;
            position(lat, rest.split('!').next()?)
        })
        .or_else(|| position(value("mlat=")?, value("mlon=")?))
        .or_else(|| {
            ["q=", "query=", "destination=", "ll=", "coordinate="]
                .into_iter()
                .find_map(named)
        })
        .or_else(|| position_from_text(parts.iter().skip_while(|p| *p != "search").nth(1)?))
        .or_else(|| start_of_list(value("geo:")?))
        // Without a place, take the middle of the visible map.
        .or_else(|| start_of_list(value("@").filter(|_| link.contains("/maps/") && !is_route)?))
        .or_else(|| {
            let mut map = parts.iter().skip_while(|part| !part.starts_with("map="));
            position(map.nth(1).filter(|_| !is_route)?, map.next()?)
        })
        // "geo:0,0?q=Name" means that the position is not known.
        .filter(|position| *position != (0.0, 0.0))
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub title: String,
    pub subtitle: String,
    /// What the stop list shows once this place is a stop. Typed coordinates have no name.
    pub stop_name: Option<String>,
    pub lon: f64,
    pub lat: f64,
}

struct TimeoutGuard(Option<leptos::prelude::TimeoutHandle>);

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.clear();
        }
    }
}

const UNREACHABLE: &str = "Could not reach the server. Check your connection and try again.";
const UNAVAILABLE: &str = "The server is temporarily unavailable. Try again in a moment.";

/// Replaces the browser's `TypeError: Failed to fetch` with advice; the detail goes to the console.
fn network_error(err: &gloo_net::Error) -> String {
    leptos::logging::warn!("[brouter-ui] request failed: {err}");
    UNREACHABLE.to_owned()
}

/// The router explains its errors in plain text. Proxies and CDNs answer with HTML pages instead.
fn route_http_error(status: u16, body: &str) -> String {
    let msg = body.trim();
    if !msg.is_empty() && !msg.starts_with('<') && msg.len() <= 1000 {
        return msg.to_owned();
    }
    match status {
        429 | 502..=504 => UNAVAILABLE.to_owned(),
        _ => format!("The route could not be calculated (HTTP {status})."),
    }
}

/// Failures where sending the same request again may succeed.
pub fn is_retryable_error(err: &str) -> bool {
    err == UNREACHABLE || err == UNAVAILABLE
}

pub(crate) async fn get_text_with_timeout(
    url: &str,
    timeout_ms: u64,
) -> Result<String, String> {
    let controller = web_sys::AbortController::new().ok();
    let _guard = TimeoutGuard(controller.as_ref().and_then(|c| {
        let c = c.clone();
        leptos::prelude::set_timeout_with_handle(
            move || {
                c.abort();
            },
            std::time::Duration::from_millis(timeout_ms),
        )
        .ok()
    }));
    let mut req = Request::get(url);
    let sig = controller.as_ref().map(|c| c.signal());
    if let Some(ref s) = sig {
        req = req.abort_signal(Some(s));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| network_error(&e))?;
    if !resp.ok() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text()
        .await
        .map_err(|e| format!("read error: {e}"))
}

fn photon_text(feature: &serde_json::Value, key: &str) -> Option<String> {
    let text = feature.get("properties")?.get(key)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn photon_street(feature: &serde_json::Value) -> Option<String> {
    let street = photon_text(feature, "street")?;
    Some(match photon_text(feature, "housenumber") {
        Some(number) => format!("{street} {number}"),
        None => street,
    })
}

/// Whether the words of `place` include the town. "Frankfurt" stands for "Frankfurt am Main",
/// but "Sankt" not for "Sankt Augustin", and "Berliner Straße" is not Berlin.
fn names_town(place: &str, town: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let main_part: Vec<_> = town
        .split_whitespace()
        .take_while(|word| word.starts_with(char::is_uppercase))
        .collect();
    let mut town_words = words(&main_part.join(" "));
    if town_words.is_empty() {
        town_words = words(town);
    }
    !town_words.is_empty() && words(place).windows(town_words.len()).any(|part| part == town_words)
}

/// Place name or street address, plus the town unless the place already says it.
fn photon_stop_name(feature: &serde_json::Value) -> Option<String> {
    let town = photon_text(feature, "city");
    let place = photon_text(feature, "name").or_else(|| photon_street(feature));
    let (Some(place), Some(town)) = (&place, &town) else {
        return place.or(town);
    };
    Some(if names_town(place, town) { place.clone() } else { format!("{place}, {town}") })
}

/// Names the place at a point, or nothing if there is none close by or Photon does not answer.
pub async fn reverse_place(lon: f64, lat: f64) -> Option<String> {
    // Five decimals are about a metre. The radius is in kilometres.
    let url = format!(
        "https://photon.komoot.io/reverse?lon={lon:.5}&lat={lat:.5}&limit=1&radius=0.25"
    );
    let text = get_text_with_timeout(&url, 3_000).await.ok()?;
    let found: serde_json::Value = serde_json::from_str(&text).ok()?;
    photon_stop_name(found.get("features")?.get(0)?)
}

/// Searches places via OSM Photon (with automatic Nominatim fallback) plus instant offline `lat, lon`.
pub async fn search_places(query: &str) -> Result<Vec<SearchResult>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    if let Some((lon, lat)) = parse_lat_lon_query(q) {
        return Ok(vec![SearchResult {
            title: format!("{lat:.5}, {lon:.5}"),
            subtitle: "Direct coordinates (lat, lon)".to_owned(),
            stop_name: None,
            lon,
            lat,
        }]);
    }

    let encoded = encode_uri_component(q);
    let photon_url = format!("https://photon.komoot.io/api/?q={encoded}&limit=6");
    if let Ok(text) = get_text_with_timeout(&photon_url, 8_000).await
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(feats) = val.get("features").and_then(|v| v.as_array())
    {
        let mut out = Vec::with_capacity(feats.len());
        for f in feats {
            let Some(coords) = f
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
            if !is_valid_lon_lat(lon, lat) {
                continue;
            }
            let get_s = |k: &str| photon_text(f, k);
            let street_line = photon_street(f);
            let title = get_s("name")
                .or_else(|| street_line.clone())
                .or_else(|| get_s("city"))
                .unwrap_or_else(|| format!("{lat:.4}, {lon:.4}"));
            let mut sub_parts = Vec::new();
            if let Some(st) = street_line
                && st != title
            {
                sub_parts.push(st);
            }
            for k in ["postcode", "city", "state", "country"] {
                if let Some(v) = get_s(k)
                    && v != title
                    && !sub_parts.contains(&v)
                {
                    sub_parts.push(v);
                }
            }
            out.push(SearchResult {
                title,
                subtitle: sub_parts.join(", "),
                stop_name: photon_stop_name(f),
                lon,
                lat,
            });
        }
        return Ok(out);
    }

    // Fallback to OSM Nominatim
    let nom_url = format!(
        "https://nominatim.openstreetmap.org/search?format=jsonv2&limit=6&q={encoded}"
    );
    let text = get_text_with_timeout(&nom_url, 8_000)
        .await
        .map_err(|e| {
            if e.starts_with("HTTP ") {
                format!("geocoder {e}")
            } else {
                format!("geocoder unavailable: {e}")
            }
        })?;
    let arr: Vec<serde_json::Value> =
        serde_json::from_str(&text).map_err(|e| format!("geocoder parse error: {e}"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let (Some(lon), Some(lat)) = (
            item.get("lon").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()),
            item.get("lat").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()),
        ) else {
            continue;
        };
        if !is_valid_lon_lat(lon, lat) {
            continue;
        }
        let display = item
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        // A house comes as "5, Hauptstraße, ...", so one part alone can be just a number.
        let stop_name = display.split(',').take(2).collect::<Vec<_>>().join(",");
        let mut split = display.splitn(2, ',');
        let title = split.next().unwrap_or("").trim().to_owned();
        let subtitle = split.next().unwrap_or("").trim().to_owned();
        out.push(SearchResult {
            title: if title.is_empty() {
                format!("{lat:.4}, {lon:.4}")
            } else {
                title
            },
            subtitle,
            stop_name: (!stop_name.is_empty()).then_some(stop_name),
            lon,
            lat,
        });
    }
    Ok(out)
}

async fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let resp = Request::get(url)
        .send()
        .await
        .map_err(|e| network_error(&e))?;
    if !resp.ok() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.json::<T>()
        .await
        .map_err(|e| format!("JSON decode error: {e}"))
}

fn parse_boot_json<T: serde::de::DeserializeOwned>(
    status: u16,
    ok: bool,
    body: &str,
) -> Result<T, String> {
    if !ok {
        return Err(format!("HTTP {status}"));
    }
    serde_json::from_str(body).map_err(|e| format!("JSON decode error: {e}"))
}

#[cfg(target_arch = "wasm32")]
async fn take_boot_response(name: &str) -> Option<Result<(u16, bool, String), String>> {
    use wasm_bindgen::JsCast;
    let window = web_sys::window()?;
    let boot = js_sys::Reflect::get(
        &window,
        &wasm_bindgen::JsValue::from_str("__brouterBoot"),
    )
    .ok()?;
    if boot.is_undefined() || boot.is_null() {
        return None;
    }
    let key = wasm_bindgen::JsValue::from_str(name);
    let promise = js_sys::Reflect::get(&boot, &key).ok()?;
    if promise.is_undefined() || promise.is_null() {
        return None;
    }
    // Single use: a later call must ask the server again instead of reading the startup answer.
    let _ = js_sys::Reflect::set(&boot, &key, &wasm_bindgen::JsValue::NULL);
    let promise = promise.dyn_into::<js_sys::Promise>().ok()?;
    let value = match wasm_bindgen_futures::JsFuture::from(promise).await {
        Ok(value) => value,
        Err(_) => return Some(Err("network error".to_owned())),
    };
    if value.is_null() || value.is_undefined() {
        return Some(Err("network error".to_owned()));
    }
    let ok = js_sys::Reflect::get(&value, &wasm_bindgen::JsValue::from_str("ok"))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let status = js_sys::Reflect::get(&value, &wasm_bindgen::JsValue::from_str("status"))
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u16;
    let text = js_sys::Reflect::get(&value, &wasm_bindgen::JsValue::from_str("text"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    Some(Ok((status, ok, text)))
}

#[cfg(not(target_arch = "wasm32"))]
async fn take_boot_response(_name: &str) -> Option<Result<(u16, bool, String), String>> {
    None
}

async fn fetch_boot_or_json<T: serde::de::DeserializeOwned>(
    name: &str,
    path: &str,
) -> Result<T, String> {
    match take_boot_response(name).await {
        Some(Ok((status, ok, body))) => parse_boot_json(status, ok, &body),
        // A network failure before the app mounted is retried once through the normal client;
        // HTTP and decode errors keep the existing fallback behavior.
        Some(Err(_)) | None => fetch_json(path).await,
    }
}

pub async fn fetch_profiles() -> Result<Vec<ProfileSummary>, String> {
    fetch_boot_or_json("profiles", "/api/profiles").await
}

pub async fn fetch_profile_source(name: &str) -> Result<String, String> {
    let resp = Request::get(&format!("/api/profiles/{}", encode_uri_component(name)))
        .send()
        .await
        .map_err(|e| network_error(&e))?;
    if !resp.ok() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text()
        .await
        .map_err(|e| format!("read error: {e}"))
}

pub async fn upload_custom_profile(body: &str) -> Result<String, String> {
    let resp = Request::post("/brouter/profile")
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(body)
        .map_err(|e| format!("request build error: {e}"))?
        .send()
        .await
        .map_err(|e| network_error(&e))?;
    let status = resp.status();
    let ok = resp.ok();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("read error: {e}"))?;
    if !ok {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(err) = json.get("error").and_then(|v| v.as_str())
        {
            return Err(err.to_owned());
        }
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.starts_with('<') || trimmed.len() > 200 {
            return Err(format!("HTTP {status}"));
        }
        return Err(format!("HTTP {status}: {trimmed}"));
    }
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid JSON response: {e}"))?;
    if let Some(err) = json.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_owned());
    }
    json.get("profileid")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "missing profileid in response".to_owned())
}

pub async fn fetch_segments() -> Result<Vec<SegmentInfo>, String> {
    fetch_boot_or_json("segments", "/api/segments").await
}

pub async fn fetch_version() -> Result<ServerVersionInfo, String> {
    fetch_json("/api/version").await
}

pub async fn fetch_route_text(
    url: &str,
    abort_signal: Option<&web_sys::AbortSignal>,
) -> Result<String, String> {
    let mut req = Request::get(url);
    if let Some(sig) = abort_signal {
        req = req.abort_signal(Some(sig));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| network_error(&e))?;
    let text = resp
        .text()
        .await
        .map_err(|e| format!("read error: {e}"))?;
    if !resp.ok() {
        return Err(route_http_error(resp.status(), &text));
    }
    Ok(text)
}

pub async fn fetch_route(
    url: &str,
    abort_signal: Option<&web_sys::AbortSignal>,
) -> Result<ComputedRoute, String> {
    let text = fetch_route_text(url, abort_signal).await?;
    parse_route_geojson(&text)
}

pub async fn fetch_roundtrip(
    url: &str,
    abort_signal: Option<&web_sys::AbortSignal>,
) -> Result<(ComputedRoute, Vec<WaypointPt>), String> {
    let text = fetch_route_text(url, abort_signal).await?;
    parse_roundtrip_geojson(&text)
}

#[derive(Default)]
struct PropInt(i32);

impl<'de> Deserialize<'de> for PropInt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PropIntVisitor;
        impl<'de> Visitor<'de> for PropIntVisitor {
            type Value = PropInt;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an integer or integer string")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(PropInt(v as i32))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(PropInt(v as i32))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(PropInt(0))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(PropInt(0))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(PropInt(v.parse::<i32>().unwrap_or(0)))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PropInt(0))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PropInt(0))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(PropInt(0))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(PropInt(0))
            }
        }
        deserializer.deserialize_any(PropIntVisitor)
    }
}

struct MessageCell(String);

impl<'de> Deserialize<'de> for MessageCell {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CellVisitor;
        impl<'de> Visitor<'de> for CellVisitor {
            type Value = MessageCell;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a message cell")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(MessageCell(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(MessageCell(v))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageCell(String::new()))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MessageCell(String::new()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MessageCell(String::new()))
            }
        }
        deserializer.deserialize_any(CellVisitor)
    }
}

struct MessageRow(Option<Vec<String>>);

impl<'de> Deserialize<'de> for MessageRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowVisitor;
        impl<'de> Visitor<'de> for RowVisitor {
            type Value = MessageRow;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a message row array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut cols = Vec::with_capacity(seq.size_hint().unwrap_or(13));
                while let Some(cell) = seq.next_element::<MessageCell>()? {
                    cols.push(cell.0);
                }
                Ok(MessageRow(Some(cols)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageRow(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MessageRow(None))
            }
        }
        deserializer.deserialize_any(RowVisitor)
    }
}

#[derive(Default)]
struct MessageTable(Vec<Vec<String>>);

impl<'de> Deserialize<'de> for MessageTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TableVisitor;
        impl<'de> Visitor<'de> for TableVisitor {
            type Value = MessageTable;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a messages array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                // Skip header row (index 0) without allocating it.
                if seq.next_element::<IgnoredAny>()?.is_none() {
                    return Ok(MessageTable(Vec::new()));
                }
                let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(row) = seq.next_element::<MessageRow>()? {
                    if let Some(cols) = row.0 {
                        rows.push(cols);
                    }
                }
                Ok(MessageTable(rows))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MessageTable(Vec::new()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MessageTable(Vec::new()))
            }
        }
        deserializer.deserialize_any(TableVisitor)
    }
}

#[derive(Default)]
struct GeoJsonProperties {
    track_length: i32,
    filtered_ascend: i32,
    total_time: i32,
    messages: Vec<Vec<String>>,
}

impl<'de> Deserialize<'de> for GeoJsonProperties {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PropsVisitor;
        impl<'de> Visitor<'de> for PropsVisitor {
            type Value = GeoJsonProperties;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a GeoJSON properties object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut props = GeoJsonProperties::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "track-length" => props.track_length = map.next_value::<PropInt>()?.0,
                        "filtered ascend" => props.filtered_ascend = map.next_value::<PropInt>()?.0,
                        "total-time" => props.total_time = map.next_value::<PropInt>()?.0,
                        "messages" => props.messages = map.next_value::<MessageTable>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(props)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(GeoJsonProperties::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(GeoJsonProperties::default())
            }
        }
        deserializer.deserialize_any(PropsVisitor)
    }
}

struct OptF64(Option<f64>);

impl<'de> Deserialize<'de> for OptF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptF64Visitor;
        impl<'de> Visitor<'de> for OptF64Visitor {
            type Value = OptF64;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an optional number")
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OptF64(v.is_finite().then_some(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OptF64(Some(v as f64)))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OptF64(Some(v as f64)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptF64(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptF64(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptF64(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptF64(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptF64(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptF64(None))
            }
        }
        deserializer.deserialize_any(OptF64Visitor)
    }
}

enum CoordEntry {
    Valid(f64, f64, Option<f64>),
    InvalidLon,
    InvalidLat,
    NotArray,
}

impl<'de> Deserialize<'de> for CoordEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CoordVisitor;
        impl<'de> Visitor<'de> for CoordVisitor {
            type Value = CoordEntry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a coordinate array [lon, lat, ele?]")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let lon = seq.next_element::<OptF64>()?.and_then(|v| v.0);
                let lat = seq.next_element::<OptF64>()?.and_then(|v| v.0);
                let ele = seq.next_element::<OptF64>()?.and_then(|v| v.0);
                while seq.next_element::<IgnoredAny>()?.is_some() {}

                let Some(lon) = lon.filter(|v| v.is_finite() && (-180.0..=180.0).contains(v)) else {
                    return Ok(CoordEntry::InvalidLon);
                };
                let Some(lat) = lat.filter(|v| v.is_finite() && (-90.0..=90.0).contains(v)) else {
                    return Ok(CoordEntry::InvalidLat);
                };
                Ok(CoordEntry::Valid(lon, lat, ele))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CoordEntry::NotArray)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(CoordEntry::NotArray)
            }
        }
        deserializer.deserialize_any(CoordVisitor)
    }
}

enum LineCoords {
    Valid(Vec<(f64, f64, Option<f64>)>),
    InvalidCoord(String),
    NotArray,
}

impl<'de> Deserialize<'de> for LineCoords {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LineCoordsVisitor;
        impl<'de> Visitor<'de> for LineCoordsVisitor {
            type Value = LineCoords;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an array of coordinates")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut coords = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                let mut idx = 0usize;
                let mut err: Option<String> = None;
                while let Some(entry) = seq.next_element::<CoordEntry>()? {
                    if err.is_none() {
                        match entry {
                            CoordEntry::Valid(lon, lat, ele) => coords.push((lon, lat, ele)),
                            CoordEntry::NotArray => err = Some("invalid coord".to_owned()),
                            CoordEntry::InvalidLon => {
                                err = Some(format!("invalid longitude at point {idx}"));
                            }
                            CoordEntry::InvalidLat => {
                                err = Some(format!("invalid latitude at point {idx}"));
                            }
                        }
                    }
                    idx += 1;
                }
                if let Some(msg) = err {
                    Ok(LineCoords::InvalidCoord(msg))
                } else {
                    Ok(LineCoords::Valid(coords))
                }
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LineCoords::NotArray)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LineCoords::NotArray)
            }
        }
        deserializer.deserialize_any(LineCoordsVisitor)
    }
}

#[derive(Default)]
struct RouteGeometry {
    coordinates: Option<LineCoords>,
}

impl<'de> Deserialize<'de> for RouteGeometry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GeomVisitor;
        impl<'de> Visitor<'de> for GeomVisitor {
            type Value = RouteGeometry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a GeoJSON geometry object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut coordinates = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "coordinates" {
                        coordinates = Some(map.next_value::<LineCoords>()?);
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(RouteGeometry { coordinates })
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RouteGeometry::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RouteGeometry::default())
            }
        }
        deserializer.deserialize_any(GeomVisitor)
    }
}

#[derive(Default)]
struct RouteFeature {
    properties: Option<GeoJsonProperties>,
    geometry: Option<RouteGeometry>,
}

impl<'de> Deserialize<'de> for RouteFeature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FeatureVisitor;
        impl<'de> Visitor<'de> for FeatureVisitor {
            type Value = RouteFeature;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a GeoJSON feature")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut properties = None;
                let mut geometry = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "properties" => properties = Some(map.next_value::<GeoJsonProperties>()?),
                        "geometry" => geometry = Some(map.next_value::<RouteGeometry>()?),
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RouteFeature {
                    properties,
                    geometry,
                })
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RouteFeature::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RouteFeature::default())
            }
        }
        deserializer.deserialize_any(FeatureVisitor)
    }
}

struct OptStr(Option<String>);

impl<'de> Deserialize<'de> for OptStr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptStrVisitor;
        impl<'de> Visitor<'de> for OptStrVisitor {
            type Value = OptStr;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an optional string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptStr(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptStr(None))
            }
        }
        deserializer.deserialize_any(OptStrVisitor)
    }
}

struct PointGeometry(Option<WaypointPt>);

impl<'de> Deserialize<'de> for PointGeometry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PtGeomVisitor;
        impl<'de> Visitor<'de> for PtGeomVisitor {
            type Value = PointGeometry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a GeoJSON geometry")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut is_point = false;
                let mut coord: Option<CoordEntry> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => {
                            let ty = map.next_value::<OptStr>()?.0;
                            is_point = ty.as_deref() == Some("Point");
                        }
                        "coordinates" => {
                            coord = Some(map.next_value::<CoordEntry>()?);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let pt = if is_point
                    && let Some(CoordEntry::Valid(lon, lat, _)) = coord
                    && is_valid_lon_lat(lon, lat)
                {
                    Some(WaypointPt::new(lon, lat))
                } else {
                    None
                };
                Ok(PointGeometry(pt))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PointGeometry(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(PointGeometry(None))
            }
        }
        deserializer.deserialize_any(PtGeomVisitor)
    }
}

struct PointFeatureCandidate(Option<WaypointPt>);

impl<'de> Deserialize<'de> for PointFeatureCandidate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PtFeatVisitor;
        impl<'de> Visitor<'de> for PtFeatVisitor {
            type Value = PointFeatureCandidate;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a GeoJSON feature")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut pt = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "geometry" {
                        pt = map.next_value::<PointGeometry>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(PointFeatureCandidate(pt))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PointFeatureCandidate(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(PointFeatureCandidate(None))
            }
        }
        deserializer.deserialize_any(PtFeatVisitor)
    }
}

struct RouteFeatureList {
    first: Option<RouteFeature>,
}

impl<'de> Deserialize<'de> for RouteFeatureList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ListVisitor;
        impl<'de> Visitor<'de> for ListVisitor {
            type Value = RouteFeatureList;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a features array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<RouteFeature>()?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RouteFeatureList { first })
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RouteFeatureList { first: None })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(RouteFeatureList { first: None })
            }
        }
        deserializer.deserialize_any(ListVisitor)
    }
}

struct RoundtripFeatureList {
    first: Option<RouteFeature>,
    waypoints: Vec<WaypointPt>,
}

impl<'de> Deserialize<'de> for RoundtripFeatureList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RtListVisitor;
        impl<'de> Visitor<'de> for RtListVisitor {
            type Value = RoundtripFeatureList;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a features array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<RouteFeature>()?;
                let mut waypoints = Vec::new();
                while let Some(cand) = seq.next_element::<PointFeatureCandidate>()? {
                    if let Some(pt) = cand.0 {
                        waypoints.push(pt);
                    }
                }
                Ok(RoundtripFeatureList { first, waypoints })
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(RoundtripFeatureList {
                    first: None,
                    waypoints: Vec::new(),
                })
            }
        }
        deserializer.deserialize_any(RtListVisitor)
    }
}

#[derive(Deserialize)]
struct RouteFeatureCollection {
    #[serde(default)]
    features: Option<RouteFeatureList>,
}

#[derive(Deserialize)]
struct RoundtripFeatureCollection {
    #[serde(default)]
    features: Option<RoundtripFeatureList>,
}

pub(crate) fn haversine_m(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    let r = 6_371_000.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon * 0.5).sin().powi(2);
    2.0 * r * a.sqrt().atan2((1.0 - a).sqrt())
}

fn build_computed_route(
    raw_coords: Vec<(f64, f64, Option<f64>)>,
    distance_m: i32,
    filtered_ascend_m: i32,
    total_time_s: i32,
    message_rows: Vec<Vec<String>>,
) -> Result<ComputedRoute, String> {
    let mut points = Vec::with_capacity(raw_coords.len());
    let mut cum_dist = 0.0f64;
    let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
    for (i, (lon, lat, ele)) in raw_coords.into_iter().enumerate() {
        if i > 0 {
            let prev: &RoutePoint = &points[i - 1];
            cum_dist += haversine_m(prev.lon, prev.lat, lon, lat);
        }
        west = west.min(lon);
        east = east.max(lon);
        south = south.min(lat);
        north = north.max(lat);
        points.push(RoutePoint {
            lon,
            lat,
            ele,
            cum_dist_m: cum_dist,
            grade_pct: 0.0,
        });
    }
    let bounds = (points.len() >= 2).then_some((west, south, east, north));

    // Classify once from measured elevations. The interpolated line below
    // is for display only and must not invent climbs across data gaps.
    let climbs = detect_climbs(points.iter().map(|p| (p.cum_dist_m, p.ele)));

    // Linearly interpolate missing elevations (bridges/tunnels/border nodes) so the chart has no vertical drop spikes
    let n_pts = points.len();
    let mut i = 0;
    while i < n_pts {
        if points[i].ele.is_none() {
            let start = i;
            while i < n_pts && points[i].ele.is_none() {
                i += 1;
            }
            let prev_ele = start.checked_sub(1).and_then(|p| points[p].ele);
            let next_ele = if i < n_pts { points[i].ele } else { None };
            match (prev_ele, next_ele) {
                (Some(e0), Some(e1)) => {
                    let d0 = points[start - 1].cum_dist_m;
                    let span_d = (points[i].cum_dist_m - d0).max(1.0);
                    for p in &mut points[start..i] {
                        let t = ((p.cum_dist_m - d0) / span_d).clamp(0.0, 1.0);
                        p.ele = Some(e0 + (e1 - e0) * t);
                    }
                }
                (Some(e), None) | (None, Some(e)) => {
                    for p in &mut points[start..i] {
                        p.ele = Some(e);
                    }
                }
                (None, None) => {}
            }
        } else {
            i += 1;
        }
    }

    // Compute smoothed terrain grade (%) over a ~60 m rolling window for clean slope coloring
    let mut win_start = 0usize;
    let mut win_end = 0usize;
    for idx in 0..n_pts {
        let cur_d = points[idx].cum_dist_m;
        while win_start + 1 < idx && cur_d - points[win_start].cum_dist_m > 30.0 {
            win_start += 1;
        }
        while win_end + 1 < n_pts && points[win_end].cum_dist_m - cur_d < 30.0 {
            win_end += 1;
        }
        let span_d = points[win_end].cum_dist_m - points[win_start].cum_dist_m;
        if span_d > 5.0
            && let (Some(e0), Some(e1)) = (points[win_start].ele, points[win_end].ele)
        {
            points[idx].grade_pct = ((e1 - e0) / span_d * 100.0).clamp(-35.0, 35.0);
        }
    }

    // Group contiguous slope-colored polyline runs into packed flat arrays (zero-JSON JS transfer)
    let sampled_indices = strided_indices(n_pts, 2500);
    let mut slope_lat_lon: Vec<f64> = Vec::with_capacity(sampled_indices.len() * 2);
    let mut slope_run_colors: Vec<u8> = Vec::new();
    let mut slope_run_counts: Vec<u32> = Vec::new();
    for pair in sampled_indices.windows(2) {
        let a = &points[pair[0]];
        let b = &points[pair[1]];
        let col_idx = slope_color_idx((a.grade_pct + b.grade_pct) * 0.5);
        if slope_run_colors.last().copied() == Some(col_idx)
            && let Some(count) = slope_run_counts.last_mut()
        {
            slope_lat_lon.push(b.lat);
            slope_lat_lon.push(b.lon);
            *count += 1;
        } else {
            slope_run_colors.push(col_idx);
            slope_run_counts.push(2);
            slope_lat_lon.push(a.lat);
            slope_lat_lon.push(a.lon);
            slope_lat_lon.push(b.lat);
            slope_lat_lon.push(b.lon);
        }
    }

    let highway_breakdown =
        aggregate_message_tag_breakdown(&message_rows, "highway", distance_m, 6);
    let surface_breakdown =
        aggregate_message_tag_breakdown(&message_rows, "surface", distance_m, 6);

    Ok(ComputedRoute {
        distance_m,
        filtered_ascend_m,
        total_time_s,
        bounds,
        slope_lat_lon,
        slope_run_colors,
        slope_run_counts,
        points,
        climbs,
        message_rows,
        highway_breakdown,
        surface_breakdown,
    })
}

fn route_from_feature(feat: RouteFeature) -> Result<ComputedRoute, String> {
    let props = feat
        .properties
        .ok_or_else(|| "missing feature properties".to_owned())?;
    let coords = feat
        .geometry
        .and_then(|g| g.coordinates)
        .ok_or_else(|| "missing geometry coordinates".to_owned())?;
    let raw_coords = match coords {
        LineCoords::Valid(c) => c,
        LineCoords::InvalidCoord(err) => return Err(err),
        LineCoords::NotArray => return Err("coordinates is not an array".to_owned()),
    };
    build_computed_route(
        raw_coords,
        props.track_length,
        props.filtered_ascend,
        props.total_time,
        props.messages,
    )
}

/// Builds a [`ComputedRoute`] directly from an [`OsmTrack`] without formatting or re-parsing GeoJSON.
pub fn route_from_osm_track(track: &OsmTrack) -> Result<ComputedRoute, String> {
    let mut raw_coords = Vec::with_capacity(track.nodes.len());
    for (i, node) in track.nodes.iter().enumerate() {
        // Divide by exact power-of-ten 1_000_000.0 so IEEE-754 rounding matches 6-decimal JSON parsing.
        let lon =
            (i64::from(node.coord.ilon) - i64::from(RawCoord::LON_OFFSET)) as f64 / 1_000_000.0;
        let lat =
            (i64::from(node.coord.ilat) - i64::from(RawCoord::LAT_OFFSET)) as f64 / 1_000_000.0;
        if !(lon.is_finite() && (-180.0..=180.0).contains(&lon)) {
            return Err(format!("invalid longitude at point {i}"));
        }
        if !(lat.is_finite() && (-90.0..=90.0).contains(&lat)) {
            return Err(format!("invalid latitude at point {i}"));
        }
        let ele = (node.selev != i16::MIN).then(|| f64::from(node.selev) / 4.0);
        raw_coords.push((lon, lat, ele));
    }

    let message_rows: Vec<Vec<String>> = track
        .aggregate_messages()
        .into_iter()
        .map(|row| row.split('\t').map(ToOwned::to_owned).collect())
        .collect();

    build_computed_route(
        raw_coords,
        track.distance,
        track.ascend,
        track.total_seconds(),
        message_rows,
    )
}

pub fn parse_route_geojson(raw: &str) -> Result<ComputedRoute, String> {
    let col: RouteFeatureCollection =
        serde_json::from_str(raw).map_err(|e| format!("GeoJSON parse error: {e}"))?;
    let feat = col
        .features
        .and_then(|f| f.first)
        .ok_or_else(|| "missing route feature".to_owned())?;
    route_from_feature(feat)
}

/// Extracts exported waypoint Point features from a roundtrip GeoJSON FeatureCollection.
pub fn parse_roundtrip_geojson(raw: &str) -> Result<(ComputedRoute, Vec<WaypointPt>), String> {
    let col: RoundtripFeatureCollection =
        serde_json::from_str(raw).map_err(|e| format!("GeoJSON parse error: {e}"))?;
    let list = col
        .features
        .ok_or_else(|| "missing route feature".to_owned())?;
    let feat = list
        .first
        .ok_or_else(|| "missing route feature".to_owned())?;
    let route = route_from_feature(feat)?;
    Ok((route, list.waypoints))
}

/// Clearly different colors, so no two entries of one bar look alike.
const TAG_PALETTE: [&str; 9] = [
    "#2563eb", "#22d3ee", "#a78bfa", "#059669", "#dc2626", "#f97316", "#92400e", "#84cc16",
    "#831843",
];

const TAG_UNSPECIFIED_COLOR: &str = "#94a3b8";

/// The color a tag value has in every bar, unless a longer entry of the bar has it already.
fn usual_tag_color(key: &str, value: &str) -> Option<&'static str> {
    let [blue, cyan, violet, green, red, orange, brown, lime, _] = TAG_PALETTE;
    if value == "unspecified" {
        return Some(TAG_UNSPECIFIED_COLOR);
    }
    Some(if key == "surface" {
        match value {
            "asphalt" | "paved" => blue,
            "concrete" | "concrete:plates" | "paving_stones" => cyan,
            "compacted" | "fine_gravel" => orange,
            "gravel" | "pebblestone" => brown,
            "unpaved" | "dirt" | "earth" | "ground" | "grass" | "mud" | "sand" => green,
            "cobblestone" | "sett" => violet,
            _ => return None,
        }
    } else {
        match value {
            "cycleway" => green,
            "path" | "footway" | "bridleway" => lime,
            "track" => brown,
            "residential" | "living_street" | "service" => blue,
            "unclassified" | "tertiary" | "tertiary_link" => violet,
            "secondary" | "secondary_link" => orange,
            "primary" | "primary_link" | "trunk" | "motorway" => red,
            _ => return None,
        }
    })
}

/// One color per entry, none twice. Usual colors come first, so that a stand-in never takes the
/// usual color of an entry further down.
fn tag_colors<'a>(key: &str, values: impl Iterator<Item = &'a str>) -> Vec<&'static str> {
    let mut colors = Vec::new();
    for value in values {
        let usual = usual_tag_color(key, value).filter(|color| !colors.contains(&Some(*color)));
        colors.push(usual);
    }
    for i in 0..colors.len() {
        if colors[i].is_none() {
            colors[i] = TAG_PALETTE.into_iter().rev().find(|color| !colors.contains(&Some(*color)));
        }
    }
    colors.into_iter().map(|color| color.unwrap_or(TAG_UNSPECIFIED_COLOR)).collect()
}

/// Aggregates distance shares by `key=value` from GeoJSON `messages` rows (col 3 = Distance, col 9 = WayTags).
pub fn aggregate_message_tag_breakdown(
    message_rows: &[Vec<String>],
    key: &str,
    track_distance_m: i32,
    limit: usize,
) -> Vec<TagShare> {
    let mut totals: HashMap<String, i32> = HashMap::new();
    let mut covered_dist = 0i32;
    let prefix = format!("{key}=");

    for cols in message_rows {
        let dist = cols
            .get(3)
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(0);
        if dist <= 0 {
            continue;
        }
        covered_dist = covered_dist.saturating_add(dist);
        let val = cols
            .get(9)
            .and_then(|tags| {
                tags.split_whitespace()
                    .find_map(|tok| tok.strip_prefix(&prefix))
            })
            .unwrap_or("unspecified");
        let entry = totals.entry(val.to_owned()).or_insert(0);
        *entry = entry.saturating_add(dist);
    }

    let denom = track_distance_m.max(covered_dist);
    if denom <= 0 {
        return Vec::new();
    }
    let uncovered = denom.saturating_sub(covered_dist);
    if uncovered > 0 {
        let entry = totals.entry("unspecified".to_owned()).or_insert(0);
        *entry = entry.saturating_add(uncovered);
    }

    let mut items: Vec<(String, i32)> = totals.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let colors = tag_colors(key, items.iter().take(limit).map(|(label, _)| label.as_str()));
    let mut out = Vec::new();
    let mut other_dist = 0i32;
    for (idx, (label, dist)) in items.into_iter().enumerate() {
        if idx < limit {
            let pct = ((f64::from(dist) / f64::from(denom)) * 1000.0).round() / 10.0;
            out.push(TagShare {
                label,
                distance_m: dist,
                percent: pct,
                color: Cow::Borrowed(colors[idx]),
            });
        } else {
            other_dist = other_dist.saturating_add(dist);
        }
    }
    if other_dist > 0 {
        let pct = ((f64::from(other_dist) / f64::from(denom)) * 1000.0).round() / 10.0;
        out.push(TagShare {
            label: "other".to_owned(),
            distance_m: other_dist,
            percent: pct,
            color: Cow::Borrowed("#cbd5e1"),
        });
    }
    out
}

/// Shareable URL hash state (`#map=12/50.05/8.68&lonlats=...&nogos=...&polygons=...&profile=trekking&profile:k=v&alt=0`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PermalinkState {
    pub map_view: Option<(u8, f64, f64)>, // (zoom, lat, lon)
    pub waypoints: Vec<WaypointPt>,
    pub nogos: Vec<NogoCircle>,
    pub nogo_polygons: Vec<NogoPolygon>,
    pub profile: Option<String>,
    pub profile_overrides: HashMap<String, String>,
    pub alternative_idx: Option<u8>,
}

impl PermalinkState {
    /// Whether the link describes a plan, not just a map position.
    pub fn has_plan(&self) -> bool {
        !(self.waypoints.is_empty() && self.nogos.is_empty() && self.nogo_polygons.is_empty())
    }

    /// Bounding box `(west, south, east, north)` around the linked stops.
    pub fn waypoint_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        self.waypoints.iter().fold(None, |acc, p| {
            let (w, s, e, n) = acc.unwrap_or((p.lon, p.lat, p.lon, p.lat));
            Some((w.min(p.lon), s.min(p.lat), e.max(p.lon), n.max(p.lat)))
        })
    }
}

/// Parses a `location.hash` string (with or without leading `#`) into `PermalinkState`.
pub fn parse_permalink_hash(hash: &str) -> PermalinkState {
    let mut out = PermalinkState::default();
    let trimmed = hash.trim().trim_start_matches('#').trim_start_matches('?');
    if trimmed.is_empty() {
        return out;
    }
    for part in trimmed.split('&') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if let Some(ov_key) = k.strip_prefix("profile:") {
            let dk = decode_uri_component(ov_key);
            let dv = decode_uri_component(v);
            if !dk.is_empty() && !dv.is_empty() {
                out.profile_overrides.insert(dk, dv);
            }
            continue;
        }
        match k {
            "map" => {
                let segs: Vec<&str> = v.split('/').collect();
                if segs.len() >= 3
                    && let (Ok(z), Ok(lat), Ok(lon)) = (
                        segs[0].parse::<u8>(),
                        segs[1].parse::<f64>(),
                        segs[2].parse::<f64>(),
                    )
                    && is_valid_lon_lat(lon, lat)
                {
                    out.map_view = Some((z.clamp(1, 20), lat, lon));
                }
            }
            "lonlats" => {
                for pt in v.split([';', '|']) {
                    let parts: Vec<&str> = pt.split(',').collect();
                    if parts.len() >= 2
                        && let (Ok(lon), Ok(lat)) =
                            (parts[0].parse::<f64>(), parts[1].parse::<f64>())
                        && is_valid_lon_lat(lon, lat)
                    {
                        let direct = parts
                            .get(2)
                            .is_some_and(|flag| flag.eq_ignore_ascii_case("d"));
                        out.waypoints.push(WaypointPt { lon, lat, direct });
                    }
                }
            }
            "nogos" => {
                for ng in v.split([';', '|']) {
                    let parts: Vec<&str> = ng.split(',').collect();
                    if parts.len() >= 3
                        && let (Ok(lon), Ok(lat), Ok(r)) = (
                            parts[0].parse::<f64>(),
                            parts[1].parse::<f64>(),
                            parts[2].parse::<f64>(),
                        )
                        && is_valid_lon_lat(lon, lat)
                        && r.is_finite()
                        && r > 0.0
                    {
                        out.nogos.push(NogoCircle {
                            lon,
                            lat,
                            radius: r.clamp(10.0, 50_000.0),
                        });
                    }
                }
            }
            "polygons" => {
                for poly_str in v.split([';', '|']) {
                    let Ok(nums) = poly_str
                        .split(',')
                        .map(str::parse::<f64>)
                        .collect::<Result<Vec<_>, _>>()
                    else {
                        continue;
                    };
                    if nums.len() >= 6 && nums.len().is_multiple_of(2) {
                        let pts: Vec<(f64, f64)> = nums
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .copied()
                            .filter(|&[lon, lat]| is_valid_lon_lat(lon, lat))
                            .map(|[lon, lat]| (lon, lat))
                            .collect();
                        if pts.len() * 2 == nums.len() && pts.len() >= 3 {
                            out.nogo_polygons.push(NogoPolygon { points: pts });
                        }
                    }
                }
            }
            "profile" => {
                let decoded = decode_uri_component(v);
                if !decoded.is_empty() {
                    out.profile = Some(decoded);
                }
            }
            "alt" | "alternativeidx" => {
                if let Ok(a) = v.parse::<u8>() {
                    out.alternative_idx = Some(a.min(3));
                }
            }
            _ => {}
        }
    }
    out
}

/// Formats current UI state into a compact `brouter-web`-compatible URL hash fragment.
pub fn format_permalink_hash(state: &PermalinkState) -> String {
    let mut parts = Vec::new();
    if let Some((zoom, lat, lon)) = state.map_view {
        parts.push(format!("map={zoom}/{lat:.4}/{lon:.4}"));
    }
    if !state.waypoints.is_empty() {
        let last_idx = state.waypoints.len().saturating_sub(1);
        let w: Vec<String> = state
            .waypoints
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if p.direct && i < last_idx {
                    format!("{:.6},{:.6},d", p.lon, p.lat)
                } else {
                    format!("{:.6},{:.6}", p.lon, p.lat)
                }
            })
            .collect();
        parts.push(format!("lonlats={}", w.join(";")));
    }
    if let Some(nogos_str) = join_nogos(&state.nogos, ";") {
        parts.push(format!("nogos={nogos_str}"));
    }
    if let Some(polys_str) = join_polygons(&state.nogo_polygons, ";") {
        parts.push(format!("polygons={polys_str}"));
    }
    if let Some(prof) = &state.profile
        && !prof.is_empty()
    {
        parts.push(format!("profile={}", encode_uri_component(prof)));
    }
    let mut ov_keys: Vec<&String> = state.profile_overrides.keys().collect();
    ov_keys.sort();
    for k in ov_keys {
        if let Some(v) = state.profile_overrides.get(k)
            && !v.is_empty()
        {
            parts.push(format!(
                "profile:{}={}",
                encode_uri_component(k),
                encode_uri_component(v)
            ));
        }
    }
    if let Some(alt) = state.alternative_idx
        && alt > 0
    {
        parts.push(format!("alt={alt}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("#{}", parts.join("&"))
    }
}

fn decode_uri_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Computes the insertion index inside `waypoints` when the user clicks `(click_lon, click_lat)`
/// on the rendered route, or on the lines between the stops while there is no route.
///
/// Every stop is first placed on the route: in order, and with the smallest total distance, so a
/// road ridden twice cannot pull a stop onto the wrong pass. The new stop then goes into the leg
/// that runs closest to the click. The first pass wins where both use the same road.
pub fn find_via_insert_index(
    waypoints: &[WaypointPt],
    route_points: &[RoutePoint],
    click_lon: f64,
    click_lat: f64,
) -> usize {
    /// Differences below this (in square metres) are rounding noise, not a closer line.
    const SAME: f64 = 0.01;
    const M_PER_DEG: f64 = 111_320.0;

    let last_stop = waypoints.len().saturating_sub(1);
    if last_stop < 2 {
        return waypoints.len().min(1);
    }

    // Planar metres around the click.
    let cos_lat = click_lat.to_radians().cos().max(0.1);
    let planar = |lon: f64, lat: f64| {
        (
            (lon - click_lon) * cos_lat * M_PER_DEG,
            (lat - click_lat) * M_PER_DEG,
        )
    };
    let stops: Vec<_> = waypoints.iter().map(|w| planar(w.lon, w.lat)).collect();
    let has_route = route_points.len() >= 2;
    let line: Vec<_> = if has_route {
        route_points.iter().map(|p| planar(p.lon, p.lat)).collect()
    } else {
        stops.clone()
    };

    // Squared distance from `p` to the part `from..=to` (0..=1) of segment `i`, and where on it.
    let nearest = |p: (f64, f64), i: usize, from: f64, to: f64| -> (f64, f64) {
        let (a, b) = (line[i], line[i + 1]);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        let along = if len2 > 0.0 {
            ((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2
        } else {
            0.0
        };
        let t = along.max(from).min(to);
        let (ex, ey) = (a.0 + t * dx - p.0, a.1 + t * dy - p.1);
        (ex * ex + ey * ey, t)
    };

    // Position of each stop on the line as segment index + fraction.
    let last_segment = line.len() - 2;
    let mut at: Vec<(usize, f64)> = (0..=last_stop).map(|i| (i, 0.0)).collect();
    at[last_stop] = (last_segment, 1.0);
    if has_route {
        // Per via stop: the smallest total so far, and the places where it got smaller. The flag
        // says that the stop before lies on the same segment.
        let mut found = vec![(f64::INFINITY, Vec::<(u32, f64, bool)>::new()); last_stop - 1];
        for i in 0..=last_segment {
            // The stops before are all on earlier segments, or the last of them is on this one.
            let mut earlier = 0.0;
            let mut here = None;
            for (stop, (best, places)) in stops[1..last_stop].iter().zip(&mut found) {
                let (d, t) = nearest(*stop, i, 0.0, 1.0);
                let (mut total, mut place) = (earlier + d, (i as u32, t, false));
                if let Some((before, from)) = here {
                    let (d, t) = nearest(*stop, i, from, 1.0);
                    if before + d < total {
                        (total, place) = (before + d, (i as u32, t, true));
                    }
                }
                earlier = *best;
                here = None;
                if total < *best - SAME {
                    *best = total;
                    places.push(place);
                    here = Some((total, place.1));
                }
            }
        }
        let mut until = last_segment;
        for (stop, (_, places)) in (1..last_stop).zip(&found).rev() {
            if let Some(&(i, t, same)) = places.iter().rfind(|place| place.0 as usize <= until) {
                let i = i as usize;
                at[stop] = (i, t);
                until = if same { i } else { i.saturating_sub(1) };
            }
        }
    }

    let mut leg = 0;
    let mut leg_d = f64::INFINITY;
    for (idx, ends) in at.windows(2).enumerate() {
        let ((from, from_t), (to, to_t)) = (ends[0], ends[1]);
        for i in from..=to {
            let lo = if i == from { from_t } else { 0.0 };
            let hi = if i == to { to_t } else { 1.0 };
            let (d, _) = nearest((0.0, 0.0), i, lo, hi);
            if d < leg_d - SAME {
                leg = idx;
                leg_d = d;
            }
        }
    }
    leg + 1
}

/// Detects a missing `.rd5` datafile name from a `brouter-server` error string.
pub fn extract_missing_segment(err: &str) -> Option<&str> {
    let marker = "datafile ";
    let start = err.find(marker)? + marker.len();
    let rest = &err[start..];
    let end = rest.find(".rd5")? + 4;
    let name = &rest[..end];
    if !name.is_empty() && !name.contains(char::is_whitespace) {
        Some(name)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_only_for_long_routed_legs_of_the_main_route() {
        let near = WaypointPt::new(8.68, 50.11);
        let far = WaypointPt::new(9.93, 49.79);
        let none = HashMap::new();
        let long = [near.clone(), far.clone()];

        let ov = preview_overrides(&long, &none, 0).expect("long route");
        assert_eq!(ov.get("pass2coefficient").map(String::as_str), Some("-1"));
        let url = build_route_url(&long, &[], &[], "trekking", &ov, 0, "geojson", 0);
        assert!(url.ends_with("&profile:pass2coefficient=-1"), "{url}");

        assert!(preview_overrides(&long, &none, 1).is_none(), "alternative");
        assert!(preview_overrides(&long, &ov, 0).is_none(), "already set");
        let short = [near.clone(), WaypointPt::new(8.70, 50.12)];
        assert!(preview_overrides(&short, &none, 0).is_none(), "short route");
        let mut direct = near;
        direct.direct = true;
        assert!(preview_overrides(&[direct, far], &none, 0).is_none(), "straight line");
    }

    #[test]
    fn permalink_round_trip() {
        let mut overrides = HashMap::new();
        overrides.insert("avoid_unsafe".to_owned(), "1".to_owned());
        let state = PermalinkState {
            map_view: Some((13, 50.1109, 8.6821)),
            waypoints: vec![
                WaypointPt {
                    lon: 8.6821,
                    lat: 50.1109,
                    direct: true,
                },
                WaypointPt::new(8.2473, 50.0782),
            ],
            nogos: vec![NogoCircle {
                lon: 8.5,
                lat: 50.1,
                radius: 150.0,
            }],
            nogo_polygons: vec![NogoPolygon {
                points: vec![(8.4, 50.0), (8.45, 50.0), (8.45, 50.05)],
            }],
            profile: Some("fastbike-lowtraffic".to_owned()),
            profile_overrides: overrides,
            alternative_idx: Some(2),
        };
        let hash = format_permalink_hash(&state);
        let parsed = parse_permalink_hash(&hash);
        assert_eq!(parsed.map_view, Some((13, 50.1109, 8.6821)));
        assert_eq!(parsed.waypoints.len(), 2);
        assert!(parsed.waypoints[0].direct);
        assert!(!parsed.waypoints[1].direct);
        assert!((parsed.waypoints[0].lon - 8.6821).abs() < 1e-5);
        assert_eq!(parsed.nogos.len(), 1);
        assert!((parsed.nogos[0].radius - 150.0).abs() < 1e-5);
        assert_eq!(parsed.nogo_polygons.len(), 1);
        assert_eq!(parsed.nogo_polygons[0].points.len(), 3);
        assert_eq!(parsed.profile.as_deref(), Some("fastbike-lowtraffic"));
        assert_eq!(
            parsed.profile_overrides.get("avoid_unsafe").map(String::as_str),
            Some("1")
        );
        assert_eq!(parsed.alternative_idx, Some(2));
    }

    #[test]
    fn tag_breakdown_aggregates_highway_and_surface() {
        let rows = vec![
            vec![
                "0".into(),
                "0".into(),
                "0".into(),
                "600".into(),
                "1000".into(),
                "0".into(),
                "0".into(),
                "0".into(),
                "0".into(),
                "highway=cycleway surface=asphalt".into(),
            ],
            vec![
                "0".into(),
                "0".into(),
                "0".into(),
                "300".into(),
                "1000".into(),
                "0".into(),
                "0".into(),
                "0".into(),
                "0".into(),
                "highway=track surface=gravel".into(),
            ],
        ];
        let hw = aggregate_message_tag_breakdown(&rows, "highway", 1000, 6);
        assert_eq!(hw[0].label, "cycleway");
        assert_eq!(hw[0].distance_m, 600);
        assert!((hw[0].percent - 60.0).abs() < 0.01);
        assert_eq!(hw[1].label, "track");
        assert_eq!(hw[2].label, "unspecified");
        assert_eq!(hw[2].distance_m, 100);
    }

    #[test]
    fn geojson_parser_interpolates_missing_elevation() {
        let sample = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {
                    "track-length": "200",
                    "filtered ascend": "10",
                    "plain-ascend": "10",
                    "total-time": "40",
                    "total-energy": "5000",
                    "cost": "250",
                    "messages": [["Longitude","Latitude"],["8680000","50110000"]]
                },
                "geometry": {
                    "type": "LineString",
                    "coordinates": [
                        [8.680, 50.110, 100.0],
                        [8.681, 50.110],
                        [8.682, 50.110, 120.0]
                    ]
                }
            }]
        }"#;
        let route = parse_route_geojson(sample).expect("parse geojson");
        assert_eq!(route.distance_m, 200);
        assert_eq!(route.points.len(), 3);
        let mid_ele = route.points[1].ele.expect("interpolated mid elevation");
        assert!((mid_ele - 110.0).abs() < 1.0, "expected ~110m, got {mid_ele}");
    }

    #[test]
    fn chart_interpolation_does_not_create_climbs_across_gaps() {
        let route = parse_route_geojson(r#"{"features":[{
            "properties": {},
            "geometry": {"coordinates": [
                [8.68, 50.10, 0], [8.68, 50.11], [8.68, 50.12, 200],
                [8.68, 50.13, 300]
            ]}
        }]}"#).unwrap();
        assert!(route.points[1].ele.is_some());
        assert_eq!(route.climbs.len(), 1);
        assert_eq!(route.climbs[0].start_m, route.points[2].cum_dist_m);
        assert_eq!(route.climbs[0].rise_m, 100.0);
    }

    #[test]
    fn via_insert_index_finds_correct_leg() {
        let wpts = vec![
            WaypointPt::new(8.0, 50.0),
            WaypointPt::new(8.5, 50.0),
            WaypointPt::new(9.0, 50.0),
        ];
        let pts: Vec<RoutePoint> = (0..=10)
            .map(|i| RoutePoint {
                lon: 8.0 + (i as f64) * 0.1,
                lat: 50.0,
                ele: Some(100.0),
                cum_dist_m: (i as f64) * 1000.0,
                grade_pct: 0.0,
            })
            .collect();
        // Click near 8.2 -> between wpt 0 (8.0) and wpt 1 (8.5) => insert at index 1
        assert_eq!(find_via_insert_index(&wpts, &pts, 8.2, 50.0), 1);
        // Click near 8.8 -> between wpt 1 (8.5) and wpt 2 (9.0) => insert at index 2
        assert_eq!(find_via_insert_index(&wpts, &pts, 8.8, 50.0), 2);
    }

    fn insert_index(stops: &[(f64, f64)], route: &[(f64, f64)], click: (f64, f64)) -> usize {
        let stops: Vec<_> = stops.iter().map(|p| WaypointPt::new(p.0, p.1)).collect();
        let route: Vec<_> = route
            .iter()
            .map(|p| RoutePoint { lon: p.0, lat: p.1, ele: None, cum_dist_m: 0.0, grade_pct: 0.0 })
            .collect();
        find_via_insert_index(&stops, &route, click.0, click.1)
    }

    #[test]
    fn via_insert_index_measures_to_the_line_of_a_straight_leg() {
        // A straight leg of two points, then a leg with many points that turns back beside it.
        let stops = [(8.0, 50.0), (8.4, 50.0), (8.2, 50.05)];
        let mut route = vec![(8.0, 50.0)];
        route.extend((0..=20).map(|i| (8.4 - f64::from(i) * 0.01, 50.0 + f64::from(i) * 0.0025)));
        assert_eq!(insert_index(&stops, &route, (8.2, 50.001)), 1);
        assert_eq!(insert_index(&stops, &route, (8.25, 50.036)), 2);
    }

    #[test]
    fn via_insert_index_keeps_stops_in_order_on_out_and_back_routes() {
        // Out along the road and back, where the way back passes stop 1 a little closer.
        let stops = [(8.0, 50.0), (8.1, 50.0001), (8.3, 50.0), (8.0, 50.0)];
        let out = (0..=30).map(|i| (8.0 + f64::from(i) * 0.01, 50.0));
        let back = (0..30).map(|i| (8.29 - f64::from(i) * 0.01, 50.00002));
        let route: Vec<_> = out.chain(back).collect();
        assert_eq!(insert_index(&stops, &route, (8.05, 49.9999)), 1);
        assert_eq!(insert_index(&stops, &route, (8.2, 49.9999)), 2);
        assert_eq!(insert_index(&stops, &route, (8.2, 50.0002)), 3);
    }

    #[test]
    fn via_insert_index_keeps_stops_in_order_on_one_straight_segment() {
        // The way to stop 1 already passes stop 2, which comes after a detour.
        let stops = [(8.0, 0.0), (8.08, 0.0), (8.02, 0.0), (8.02, 0.05)];
        let route = [(8.0, 0.0), (8.08, 0.0), (8.05, 0.005), (8.02, 0.0), (8.02, 0.05)];
        assert_eq!(insert_index(&stops, &route, (8.05, 0.005)), 2);
        assert_eq!(insert_index(&stops, &route, (8.05, 0.0)), 1);
        assert_eq!(insert_index(&stops, &route, (8.02, 0.03)), 3);
        // Two stops in riding order on the same segment.
        let stops = [(8.0, 0.0), (8.02, 0.0), (8.06, 0.0), (8.08, 0.0)];
        for (leg, lon) in [8.01, 8.04, 8.07].into_iter().enumerate() {
            assert_eq!(insert_index(&stops, &route[..2], (lon, 0.0001)), leg + 1);
        }
    }

    #[test]
    fn via_insert_index_prefers_the_first_pass_on_a_shared_road() {
        let stops = [(8.0, 50.0), (8.3, 50.0), (8.0, 50.0)];
        let route: Vec<_> = (0..=60)
            .map(|i: i32| (8.0 + f64::from(30 - (i - 30).abs()) * 0.01, 50.0))
            .collect();
        for lon in [8.005, 8.113, 8.29] {
            assert_eq!(insert_index(&stops, &route, (lon, 50.0003)), 1);
        }
    }

    #[test]
    fn via_insert_index_follows_a_loop_back_to_the_start() {
        let stops = [(8.0, 50.0), (8.1, 50.0), (8.1, 50.1), (8.0, 50.1), (8.0, 50.0)];
        let clicks = [(8.05, 49.999), (8.101, 50.05), (8.05, 50.101), (7.999, 50.05)];
        for (leg, click) in clicks.into_iter().enumerate() {
            assert_eq!(insert_index(&stops, &stops, click), leg + 1);
            // Without a route the lines between the stops decide.
            assert_eq!(insert_index(&stops, &[], click), leg + 1);
        }
    }

    #[test]
    fn via_insert_index_handles_short_lists_and_long_routes() {
        assert_eq!(insert_index(&[], &[], (8.0, 50.0)), 0);
        assert_eq!(insert_index(&[(8.0, 50.0)], &[], (8.0, 50.0)), 1);
        assert_eq!(insert_index(&[(8.0, 50.0), (9.0, 50.0)], &[], (9.5, 50.0)), 1);

        let route: Vec<_> = (0..100_000).map(|i| (8.0 + f64::from(i) * 1e-5, 50.0)).collect();
        let stops: Vec<_> = (0..=20).map(|i| (8.0 + f64::from(i) * 0.05, 50.0)).collect();
        assert_eq!(insert_index(&stops, &route, (8.523, 50.0001)), 11);
    }

    #[test]
    fn gpx_parser_extracts_track_points() {
        let gpx = r#"<?xml version="1.0"?>
        <gpx version="1.1">
          <trk><trkseg>
            <trkpt lat="50.1109" lon="8.6821"><ele>112</ele></trkpt>
            <trkpt lon='8.6900' lat='50.1200'/>
          </trkseg></trk>
        </gpx>"#;
        let track = crate::parcours::parse_gpx_track(gpx, "track.gpx").unwrap();
        assert_eq!(track.points.len(), 2);
        assert!((track.points[0].lon - 8.6821).abs() < 1e-6);
        assert!((track.points[0].lat - 50.1109).abs() < 1e-6);
        assert!((track.points[1].lon - 8.69).abs() < 1e-6);
    }

    #[test]
    fn missing_segment_detection() {
        assert_eq!(
            extract_missing_segment("map access error: datafile E10_N50.rd5 not found"),
            Some("E10_N50.rd5")
        );
        assert_eq!(extract_missing_segment("no route found"), None);
    }

    #[test]
    fn build_route_url_encodes_params_and_overrides() {
        let wpts = vec![
            WaypointPt {
                lon: 8.6821,
                lat: 50.1109,
                direct: true,
            },
            WaypointPt::new(8.2473, 50.0782),
        ];
        let polys = vec![NogoPolygon {
            points: vec![(8.4, 50.0), (8.45, 50.0), (8.45, 50.05)],
        }];
        let mut ov = HashMap::new();
        ov.insert("avoid_unsafe".to_owned(), "1".to_owned());
        let url = build_route_url(&wpts, &[], &polys, "trekking", &ov, 1, "geojson", 3);
        assert!(url.contains("profile=trekking"));
        assert!(url.contains("alternativeidx=1"));
        assert!(url.contains("straight=0"));
        assert!(url.contains("polygons=8.400000,50.000000,8.450000,50.000000,8.450000,50.050000"));
        assert!(url.contains("profile:avoid_unsafe=1"));
    }

    #[test]
    fn reverse_waypoints_preserves_direct_legs_and_rejects_bad_polygons() {
        let mut wpts = vec![
            WaypointPt { lon: 1.0, lat: 1.0, direct: true },
            WaypointPt { lon: 2.0, lat: 2.0, direct: false },
            WaypointPt { lon: 3.0, lat: 3.0, direct: false },
        ];
        reverse_waypoints(&mut wpts);
        assert_eq!(wpts[0].lon, 3.0);
        assert!(!wpts[0].direct);
        assert_eq!(wpts[1].lon, 2.0);
        assert!(wpts[1].direct);
        assert_eq!(wpts[2].lon, 1.0);
        assert!(!wpts[2].direct);

        // Two invalid fields inside a polygon must reject the entire polygon instead of shifting pairs
        let parsed = parse_permalink_hash("#polygons=8.4,bad,8.45,50.0,bad,50.05,8.4,50.05");
        assert!(parsed.nogo_polygons.is_empty());
    }

    #[test]
    fn parse_lat_lon_query_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_lat_lon_query("50.1109, 8.6821"), Some((8.6821, 50.1109)));
        assert_eq!(parse_lat_lon_query("  -33.8688  151.2093 "), Some((151.2093, -33.8688)));
        assert_eq!(parse_lat_lon_query("90, -180"), Some((-180.0, 90.0)));
        assert_eq!(parse_lat_lon_query("91.0, 8.0"), None);
        assert_eq!(parse_lat_lon_query("50.0, 181.0"), None);
        assert_eq!(parse_lat_lon_query("Frankfurt"), None);
        assert_eq!(parse_lat_lon_query("50.1, 8.6, 100"), None);
        assert_eq!(parse_lat_lon_query("NaN, 8.6"), None);
    }

    #[track_caller]
    fn assert_position(input: &str, lat: f64, lon: f64) {
        let found = parse_lat_lon_query(input);
        assert!(
            found.is_some_and(|(x, y)| (x - lon).abs() < 1e-5 && (y - lat).abs() < 1e-5),
            "{input}: {found:?}"
        );
    }

    #[test]
    fn parse_lat_lon_query_reads_common_notations() {
        for input in [
            "(50.1109, 8.6821)",
            "[50.1109, 8.6821]",
            "50.1109,8.6821",
            "50.1109; 8.6821",
            "50.1109° N, 8.6821° E",
            "50.1109°N 8.6821°E",
            "50.1109° 8.6821°",
            "50.1109° N 8.6821°",
            "N 50.1109 E 8.6821",
            "n50.1109, e8.6821",
            "8.6821 E 50.1109 N",
            "E 8.6821, N 50.1109",
            "50.1109 N, 8.6821 O",
            "50,1109 8,6821",
            "50,1109; 8,6821",
            "50,1109, 8,6821",
            "50,1109° N, 8,6821° O",
            "N 50° 06.654 E 008° 40.926",
            "N 50° 06,654' E 008° 40,926'",
            "50° 06,654,8° 40,926",
            "N50 06.654 E008 40.926",
            "50° 06.654', 8° 40.926'",
            "50 06.654, 8 40.926",
            "50°06'39.24\"N 8°40'55.56\"E",
            "50° 06′ 39.24″ N, 8° 40′ 55.56″ E",
            "50°06’39,24” N 8°40’55,56” O",
            "50°06'39.24'' 8°40'55.56''",
        ] {
            assert_position(input, 50.1109, 8.6821);
        }
        assert_position("33.8688° S, 151.2093° E", -33.8688, 151.2093);
        assert_position("22°54'30\"S 43°11'47\"W", -22.908333, -43.196389);
        assert_position("\u{2212}0° 30', \u{2212}78° 30'", -0.5, -78.5);
        assert_position("50.0 8.0", 50.0, 8.0);
        assert_position("50,123", 50.0, 123.0);
    }

    #[test]
    fn parse_lat_lon_query_reads_map_links() {
        for input in [
            "geo:50.1109,8.6821",
            "geo:50.1109,8.6821?z=15",
            "geo:50.1109,8.6821,110;u=35",
            "geo:0,0?q=50.1109,8.6821(Name)",
            "geo:0,0?q=50.1109%2C8.6821%28Name%29",
            "https://www.google.com/maps/@50.1109,8.6821,15z",
            "https://www.google.de/maps/place/R%C3%B6mer/@50.2,8.7,17z/data=!3m1!4b1!4m6!3m5!1s0x47bd0:0x1!8m2!3d50.1109!4d8.6821!16s%2Fm%2F0?entry=ttu",
            "https://www.google.com/maps?q=50.1109,8.6821&z=15",
            "https://maps.google.com/?q=loc:50.1109+8.6821",
            "https://maps.google.com/?q=50%C2%B006'39.24%22N+8%C2%B040'55.56%22E",
            "https://maps.google.com/?q=Roemer&ll=50.1109,8.6821",
            "https://www.google.com/maps/search/?api=1&query=50.1109%2C8.6821",
            "https://www.google.com/maps/search/50.1109,+8.6821?entry=tts",
            "https://www.google.com/maps/dir/?api=1&origin=50.2,8.7&destination=50.1109,8.6821",
            "https://www.openstreetmap.org/?mlat=50.1109&mlon=8.6821#map=15/50.2/8.7",
            "https://www.openstreetmap.org/#map=15/50.1109/8.6821&layers=C",
            "https://maps.apple.com/?ll=50.1109,8.6821&q=Roemer",
            "https://maps.apple.com/?q=50.1109,8.6821",
            "https://maps.apple.com/place?coordinate=50.1109,8.6821&name=Roemer",
        ] {
            assert_position(input, 50.1109, 8.6821);
        }
        for input in [
            "geo:0,0?q=Hauptstra%C3%9Fe+5",
            "https://maps.app.goo.gl/AbC123",
            "https://www.google.com/maps/dir/Mainz/Frankfurt/@50.1,8.5,11z/data=!3m1!4b1",
            "https://www.openstreetmap.org/directions?route=50.1,8.6;50.2,8.7#map=12/50.1/8.6",
            "https://www.openstreetmap.org/#map=15/95.1/8.6",
            "https://brouter.courses/#map=13/50.1130/8.6670&lonlats=8.6821,50.1109;8.6512,50.1155",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
    }

    #[test]
    fn parse_lat_lon_query_leaves_addresses_to_the_search() {
        for input in [
            "",
            "Hauptstraße 5, 60311 Frankfurt",
            "12, 14 Rue X",
            "A5",
            "E 5",
            "N7, E5",
            "50 N 100 W",
            "50 8",
            "50",
            "50.1109",
            "50,1109",
            "12-14",
            "12.5-14.5",
            "12,14 16,18",
            "12,14,16,18",
            "12 14, 16 18",
            "12, 14, 16",
            "60311 10115",
            "60311, 10115",
            "24.12.2026 8.5",
            "5'10\" 6'2\"",
            "95.1° N, 8.6° E",
            "50.1° N, 8.6° N",
            "50°61' N, 8°40' E",
            "50.5°30' N, 8° E",
            "-50.1 S, 8.6 E",
            "50.1°, 8.6° x",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
    }

    #[test]
    fn parse_lat_lon_query_needs_a_clear_side_for_a_single_compass_letter() {
        for input in [
            "50.1109 S 8.6821",
            "50.1109 N 8.6821",
            "8.6821 W 50.1109",
            "50.5 S 12",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
        assert_position("50.1109 S, 8.6821", -50.1109, 8.6821);
        assert_position("50.1109° S 8.6821°", -50.1109, 8.6821);
    }

    #[test]
    fn parse_lat_lon_query_keeps_encoded_addresses_in_links_whole() {
        for input in [
            "https://www.google.com/maps/search/12,+14%2F16+Main+St/",
            "geo:0,0?q=12%2C+14%2F16+Main+St",
            "https://maps.apple.com/?q=12%2C+14+%26+Sons",
        ] {
            assert_eq!(parse_lat_lon_query(input), None, "{input}");
        }
        // The address is not a position, so the visible map is used.
        assert_position(
            "https://www.google.com/maps/search/12,+14%2F16+Main+St/@50.1109,8.6821,17z",
            50.1109,
            8.6821,
        );
        // Some apps also encode the "!" of the place.
        assert_position(
            "https://www.google.com/maps/place/A/@50.2,8.7,17z/data=%213m1%214b1%218m2%213d50.1109%214d8.6821",
            50.1109,
            8.6821,
        );
    }

    #[test]
    fn parse_lat_lon_query_refuses_very_long_text() {
        let spaces = " ".repeat(100);
        assert_eq!(parse_lat_lon_query(&format!("50.1109,{spaces}8.6821")), None);
        assert_eq!(parse_lat_lon_query(&"1,1".repeat(34_000)), None);
    }

    #[test]
    fn slope_color_covers_full_gradient_ramp() {
        assert_eq!(slope_color(-10.0), "#15803d");
        assert_eq!(slope_color(-6.0), "#15803d");
        assert_eq!(slope_color(-4.0), "#22c55e");
        assert_eq!(slope_color(-2.0), "#22c55e");
        assert_eq!(slope_color(0.0), "#2563eb");
        assert_eq!(slope_color(1.9), "#2563eb");
        assert_eq!(slope_color(2.0), "#eab308");
        assert_eq!(slope_color(4.9), "#eab308");
        assert_eq!(slope_color(5.0), "#f97316");
        assert_eq!(slope_color(7.9), "#f97316");
        assert_eq!(slope_color(8.0), "#dc2626");
        assert_eq!(slope_color(15.0), "#dc2626");
    }

    #[test]
    fn build_roundtrip_url_clamps_bounds_and_includes_nogos() {
        let start = WaypointPt::new(8.6821, 50.1109);
        let nogos = vec![NogoCircle {
            lon: 8.67,
            lat: 50.11,
            radius: 250.0,
        }];
        let mut ov = HashMap::new();
        ov.insert("stick_to_cycleroutes".to_owned(), "1".to_owned());

        let url = build_roundtrip_url(&start, 200.0, 135.5, 20, &nogos, &[], "trekking", &ov, 0);
        assert!(url.contains("engineMode=4"));
        assert!(url.contains("exportWaypoints=1"));
        assert!(url.contains("roundtripDistance=100000")); // clamped to 100 km
        assert!(url.contains("roundtripDirection=135.5"));
        assert!(url.contains("roundtripPoints=12")); // clamped to 12
        assert!(url.contains("nogos=8.670000,50.110000,250"));
        assert!(url.contains("profile:stick_to_cycleroutes=1"));

        let low = build_roundtrip_url(&start, 0.01, 0.0, 1, &[], &[], "fastbike", &HashMap::new(), 1);
        assert!(low.contains("roundtripDistance=100")); // clamped to 0.1 km
        assert!(low.contains("roundtripPoints=3")); // clamped to 3
    }

    #[test]
    fn permalink_handles_malformed_empty_and_multi_feature_hashes() {
        let empty = parse_permalink_hash("");
        assert!(empty.waypoints.is_empty());
        assert!(empty.map_view.is_none());
        assert!(empty.profile.is_none());

        let bare = parse_permalink_hash("#");
        assert!(bare.waypoints.is_empty());

        // Negative hemispheres, multiple nogos, multiple overrides, malformed entries skipped safely
        let mut ov = HashMap::new();
        ov.insert("avoid_unsafe".to_owned(), "1".to_owned());
        ov.insert("totalMass".to_owned(), "95".to_owned());
        let state = PermalinkState {
            map_view: Some((11, -33.8688, -70.6693)),
            waypoints: vec![
                WaypointPt::new(-70.6693, -33.8688),
                WaypointPt {
                    lon: -70.6500,
                    lat: -33.8500,
                    direct: true,
                },
                WaypointPt::new(-70.6300, -33.8400),
            ],
            nogos: vec![
                NogoCircle { lon: -70.66, lat: -33.86, radius: 100.0 },
                NogoCircle { lon: -70.64, lat: -33.85, radius: 220.0 },
            ],
            nogo_polygons: vec![
                NogoPolygon { points: vec![(-70.66, -33.86), (-70.65, -33.86), (-70.65, -33.85)] },
                NogoPolygon { points: vec![(-70.64, -33.85), (-70.63, -33.85), (-70.63, -33.84), (-70.64, -33.84)] },
            ],
            profile: Some("custom_12345_1".to_owned()),
            profile_overrides: ov,
            alternative_idx: Some(3),
        };
        let hash = format_permalink_hash(&state);
        let parsed = parse_permalink_hash(&hash);
        assert_eq!(parsed.waypoints.len(), 3);
        assert!(!parsed.waypoints[0].direct);
        assert!(parsed.waypoints[1].direct);
        assert!(!parsed.waypoints[2].direct);
        assert_eq!(parsed.nogos.len(), 2);
        assert_eq!(parsed.nogo_polygons.len(), 2);
        assert_eq!(parsed.nogo_polygons[1].points.len(), 4);
        assert_eq!(parsed.profile.as_deref(), Some("custom_12345_1"));
        assert_eq!(parsed.profile_overrides.len(), 2);
        assert_eq!(parsed.alternative_idx, Some(3));
    }

    #[test]
    fn parse_route_geojson_rejects_malformed_and_handles_missing_elevations() {
        assert!(parse_route_geojson("not json").is_err());
        assert!(parse_route_geojson(r#"{"type":"FeatureCollection","features":[]}"#).is_err());

        // Route where no coordinates have elevation values
        let no_ele = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {
                    "track-length": "500",
                    "filtered ascend": "0",
                    "plain-ascend": "0",
                    "total-time": "100",
                    "total-energy": "1000",
                    "cost": "500"
                },
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[8.68, 50.11], [8.685, 50.11]]
                }
            }]
        }"#;
        let parsed = parse_route_geojson(no_ele).expect("parse route without elevations");
        assert_eq!(parsed.points.len(), 2);
        assert!(parsed.points.iter().all(|p| p.ele.is_none()));
        assert!(parsed.points[1].cum_dist_m > 300.0);
    }

    #[test]
    fn parse_roundtrip_geojson_extracts_point_waypoints() {
        let rt = r#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "track-length": "4200",
                        "filtered ascend": "35",
                        "plain-ascend": "30",
                        "total-time": "900",
                        "total-energy": "80000",
                        "cost": "4500"
                    },
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[8.68, 50.11, 100.0], [8.69, 50.12, 120.0], [8.68, 50.11, 100.0]]
                    }
                },
                {
                    "type": "Feature",
                    "properties": { "name": "from" },
                    "geometry": { "type": "Point", "coordinates": [8.68, 50.11] }
                },
                {
                    "type": "Feature",
                    "properties": { "name": "rt1" },
                    "geometry": { "type": "Point", "coordinates": [8.69, 50.12] }
                },
                {
                    "type": "Feature",
                    "properties": { "name": "rt_end" },
                    "geometry": { "type": "Point", "coordinates": [8.68, 50.11] }
                }
            ]
        }"#;
        let (route, wpts) = parse_roundtrip_geojson(rt).expect("parse roundtrip");
        assert_eq!(route.distance_m, 4200);
        assert_eq!(wpts.len(), 3);
        assert!((wpts[1].lon - 8.69).abs() < 1e-6);
    }

    #[test]
    fn tag_breakdown_buckets_tail_into_other() {
        let mut rows = Vec::new();
        for (tag, dist) in [
            ("asphalt", 400),
            ("paved", 250),
            ("gravel", 150),
            ("compacted", 100),
            ("dirt", 60),
            ("cobblestone", 40),
        ] {
            rows.push(vec![
                "0".into(), "0".into(), "0".into(), dist.to_string(),
                "1000".into(), "0".into(), "0".into(), "0".into(), "0".into(),
                format!("surface={tag}"),
            ]);
        }
        let shares = aggregate_message_tag_breakdown(&rows, "surface", 1000, 3);
        assert_eq!(shares.len(), 4); // top 3 + "other"
        assert_eq!(shares[0].label, "asphalt");
        assert_eq!(shares[1].label, "paved");
        assert_eq!(shares[2].label, "gravel");
        assert_eq!(shares[3].label, "other");
        assert_eq!(shares[3].distance_m, 200);
        assert_eq!(shares.iter().map(|s| s.distance_m).sum::<i32>(), 1000);
    }

    #[test]
    fn tag_breakdown_never_repeats_a_color() {
        for (key, tags) in [
            ("surface", ["asphalt", "paved", "concrete", "paving_stones", "sett", "cobblestone"]),
            ("highway", ["tertiary", "unclassified", "path", "footway", "pedestrian", "steps"]),
        ] {
            let mut rows: Vec<Vec<String>> = tags
                .iter()
                .map(|tag| {
                    let mut row = vec!["0".to_owned(); 10];
                    row[3] = "100".into();
                    row[9] = format!("{key}={tag}");
                    row
                })
                .collect();
            rows.push(rows[0].clone());
            let shares = aggregate_message_tag_breakdown(&rows, key, 750, 6);
            assert_eq!(shares.len(), 7);
            let colors: std::collections::HashSet<_> = shares.iter().map(|s| &s.color).collect();
            assert_eq!(colors.len(), shares.len());
        }
        // Path and track keep their usual colors although others need a stand-in before them.
        let values = ["tertiary", "unclassified", "path", "footway", "track"];
        let colors = tag_colors("highway", values.into_iter());
        for i in [0, 2, 4] {
            assert_eq!(Some(colors[i]), usual_tag_color("highway", values[i]));
        }
    }

    #[test]
    fn gpx_parser_supports_rtept_and_filters_invalid_coords() {
        let gpx = r#"<gpx>
            <rte>
                <rtept lat="48.1372" lon="11.5755"/>
                <rtept lat="999.0" lon="11.5800"/>
                <rtept lat="48.1400" lon="11.5900"/>
            </rte>
        </gpx>"#;
        let track = crate::parcours::parse_gpx_track(gpx, "track.gpx").unwrap();
        assert_eq!(track.points.len(), 2);
        assert!((track.points[0].lon - 11.5755).abs() < 1e-6);
        assert!((track.points[1].lat - 48.1400).abs() < 1e-6);
        assert!(crate::parcours::parse_gpx_track("not xml at all", "track.gpx").is_err());
    }

    #[test]
    fn reverse_waypoints_edge_cases() {
        let mut empty: Vec<WaypointPt> = Vec::new();
        reverse_waypoints(&mut empty);
        assert!(empty.is_empty());

        let mut single = vec![WaypointPt { lon: 8.0, lat: 50.0, direct: true }];
        reverse_waypoints(&mut single);
        assert!(!single[0].direct);

        let mut five = vec![
            WaypointPt { lon: 1.0, lat: 1.0, direct: true },
            WaypointPt { lon: 2.0, lat: 2.0, direct: false },
            WaypointPt { lon: 3.0, lat: 3.0, direct: true },
            WaypointPt { lon: 4.0, lat: 4.0, direct: false },
            WaypointPt { lon: 5.0, lat: 5.0, direct: false },
        ];
        reverse_waypoints(&mut five);
        let lons: Vec<f64> = five.iter().map(|w| w.lon).collect();
        let flags: Vec<bool> = five.iter().map(|w| w.direct).collect();
        assert_eq!(lons, vec![5.0, 4.0, 3.0, 2.0, 1.0]);
        assert_eq!(flags, vec![false, true, false, true, false]);
    }

    #[test]
    fn append_pois_to_url_encodes_and_sanitizes_pinned_pois() {
        use crate::enrichment::{PinnedPoi, PoiCategory};

        let base = "/brouter?lonlats=8.6,50.1|8.7,50.2&profile=tretvieh&format=gpx".to_owned();
        assert_eq!(append_pois_to_url(base.clone(), &[]), base);

        let pois = vec![
            PinnedPoi {
                id: "node/1".into(),
                name: "Bike | Repair, Hub".into(),
                lon: 8.65,
                lat: 50.12,
                category: PoiCategory::Bike,
            },
            PinnedPoi {
                id: "node/2".into(),
                name: "Fountain".into(),
                lon: 8.68,
                lat: 50.15,
                category: PoiCategory::Water,
            },
        ];
        let with_pois = append_pois_to_url(base, &pois);
        assert!(with_pois.ends_with("&pois=8.650000,50.120000,Bike%20Repair%20Hub|8.680000,50.150000,Fountain"));
    }

    #[test]
    fn route_errors_keep_router_messages_and_hide_proxy_pages() {
        let missing = "datafile W10_N50.rd5 not found";
        assert_eq!(route_http_error(400, &format!(" {missing}\n")), missing);
        assert!(!is_retryable_error(missing));

        let page = "<!doctype html><h1>Service Unavailable</h1>";
        assert_eq!(route_http_error(503, page), UNAVAILABLE);
        assert!(is_retryable_error(&route_http_error(429, "")));
        let other = route_http_error(500, page);
        assert!(other.contains("HTTP 500") && !other.contains('<'));
        assert!(route_http_error(500, &"x".repeat(5000)).len() < 100);
    }

    #[test]
    fn permalink_without_a_view_exposes_the_area_to_show() {
        let link = parse_permalink_hash("#lonlats=13.5,52.5;13.4,52.6");
        assert!(link.has_plan());
        assert_eq!(link.map_view, None);
        assert_eq!(link.waypoint_bounds(), Some((13.4, 52.5, 13.5, 52.6)));

        let view_only = parse_permalink_hash("#map=12/50/8");
        assert!(!view_only.has_plan());
        assert_eq!(view_only.waypoint_bounds(), None);
    }

    #[test]
    fn boot_responses_use_the_same_success_and_error_shapes_as_fetch_json() {
        let parsed: Vec<SegmentInfo> = parse_boot_json(
            200,
            true,
            r#"[{"name":"E5_N50","min_lon":0,"min_lat":0,"max_lon":1,"max_lat":1,"size_bytes":7}]"#,
        )
        .unwrap();
        assert_eq!(parsed[0].name, "E5_N50");
        assert_eq!(parse_boot_json::<Vec<SegmentInfo>>(503, false, "").unwrap_err(), "HTTP 503");
        assert!(
            parse_boot_json::<Vec<SegmentInfo>>(200, true, "<html>not json</html>")
                .unwrap_err()
                .starts_with("JSON decode error:")
        );
    }

    #[test]
    fn stop_names_are_a_place_or_address_with_its_town() {
        let name = |props: serde_json::Value| {
            photon_stop_name(&serde_json::json!({ "properties": props }))
        };
        let town = "Bad Vilbel";
        let address = serde_json::json!({ "street": "Niddaplatz", "housenumber": "2", "city": town });
        assert_eq!(name(address).as_deref(), Some("Niddaplatz 2, Bad Vilbel"));
        let cafe = serde_json::json!({ "name": "Café", "street": "Niddaplatz", "city": town });
        assert_eq!(name(cafe).as_deref(), Some("Café, Bad Vilbel"));
        let station = serde_json::json!({ "name": "Bahnhof Bad Vilbel", "city": town });
        assert_eq!(name(station).as_deref(), Some("Bahnhof Bad Vilbel"));
        let main_station =
            serde_json::json!({ "name": "Frankfurt Hauptbahnhof", "city": "Frankfurt am Main" });
        assert_eq!(name(main_station).as_deref(), Some("Frankfurt Hauptbahnhof"));
        let street = serde_json::json!({ "street": "Bad Nauheimer Weg", "city": town });
        assert_eq!(name(street).as_deref(), Some("Bad Nauheimer Weg, Bad Vilbel"));
        assert_eq!(name(serde_json::json!({ "city": town })).as_deref(), Some(town));
        for (place, town, known) in [
            ("Berliner Straße 5", "Berlin", false),
            ("Autohaus Meier", "Au", false),
            ("Sankt Martin", "Sankt Augustin", false),
            ("Bahnhof München-Pasing", "München", true),
            ("Rathaus Frankfurt (Oder)", "Frankfurt (Oder)", true),
        ] {
            assert_eq!(names_town(place, town), known, "{place}, {town}");
        }
        assert_eq!(name(serde_json::json!({ "name": " ", "country": "DE" })), None);
    }
}

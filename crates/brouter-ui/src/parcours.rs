//! Multi-segment mandatory parcours GPX parsing, free-leg planning models,
//! combined race statistics, and individual / stitched full-race GPX 1.1 export.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use brouter_util::escape_xml10;
use serde::{Deserialize, Serialize};

use crate::api::{ComputedRoute, WaypointPt, compute_geo_bounds, haversine_m, is_valid_lon_lat};
use crate::enrichment::{PinnedPoi, RouteProjectionIndex};

/// High-contrast jewel/magenta/teal palette for mandatory parcours overlays,
/// deliberately distinct from BRouter's green-blue-yellow-orange-red slope ramp.
/// White labels sit on these colors, so each needs a contrast of at least 4.5:1.
pub const PARCOURS_PALETTE: &[&str] = &[
    "#9333ea", // Purple
    "#0a7f9c", // Cyan
    "#db2777", // Pink / Rose
    "#0f766e", // Teal
    "#7c3aed", // Violet
    "#c026d3", // Fuchsia
    "#0369a1", // Sky
    "#be185d", // Crimson Rose
];

pub fn parcours_color_for_index(idx: usize) -> &'static str {
    PARCOURS_PALETTE[idx % PARCOURS_PALETTE.len()]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpxTrackPoint {
    pub lon: f64,
    pub lat: f64,
    pub ele: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedGpxTrack {
    pub name: String,
    pub points: Vec<GpxTrackPoint>,
    pub distance_m: i32,
    pub ascent_m: i32,
    pub descent_m: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParcoursSegment {
    pub id: u64,
    pub name: String,
    pub points: Arc<[GpxTrackPoint]>,
    pub distance_m: i32,
    pub ascent_m: i32,
    pub descent_m: i32,
    pub color: &'static str,
    pub visible: bool,
}

impl ParcoursSegment {
    pub fn start_coord(&self) -> Option<(f64, f64)> {
        self.points.first().map(|p| (p.lon, p.lat))
    }

    pub fn end_coord(&self) -> Option<(f64, f64)> {
        self.points.last().map(|p| (p.lon, p.lat))
    }

    pub fn coords(&self) -> Vec<(f64, f64)> {
        self.points.iter().map(|p| (p.lon, p.lat)).collect()
    }

    pub fn geo_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        compute_geo_bounds(self.points.iter().map(|p| (p.lon, p.lat)))
    }

    pub fn reverse_direction(&mut self) {
        let mut reversed = self.points.to_vec();
        reversed.reverse();
        self.points = Arc::from(reversed);
        std::mem::swap(&mut self.ascent_m, &mut self.descent_m);
    }
}

/// Identifies a free routing leg connecting the end of `from_segment_id` to the start of `to_segment_id`.
pub type FreeLegKey = (u64, u64);

fn replace_if_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    let changed = *slot != value;
    if changed {
        *slot = value;
    }
    changed
}

#[derive(Debug, Clone, PartialEq)]
pub struct SavedFreeLeg {
    /// Intermediate via-points between the anchored start (`from.end`) and end (`to.start`).
    pub via_waypoints: Vec<WaypointPt>,
    /// Whether the first segment leaving the start anchor is a direct beeline leg.
    pub start_direct: bool,
    pub profile: String,
    pub custom_profile_id: Option<String>,
    pub param_overrides: HashMap<String, String>,
    pub alternative_idx: u8,
    pub route: Option<Arc<ComputedRoute>>,
    /// `route` was computed for earlier inputs and its replacement has not arrived yet.
    pub route_outdated: bool,
    pub error: Option<String>,
}

impl SavedFreeLeg {
    pub fn new(
        profile: String,
        custom_profile_id: Option<String>,
        param_overrides: HashMap<String, String>,
    ) -> Self {
        Self {
            via_waypoints: Vec::new(),
            start_direct: false,
            profile,
            custom_profile_id,
            param_overrides,
            alternative_idx: 0,
            route: None,
            route_outdated: false,
            error: None,
        }
    }

    pub fn effective_profile(&self) -> &str {
        self.custom_profile_id
            .as_deref()
            .unwrap_or(&self.profile)
    }

    /// Builds the full waypoint sequence `[start_anchor, ...via_waypoints, end_anchor]`.
    pub fn build_waypoints(&self, start: (f64, f64), end: (f64, f64)) -> Vec<WaypointPt> {
        let mut out = Vec::with_capacity(self.via_waypoints.len() + 2);
        out.push(WaypointPt {
            lon: start.0,
            lat: start.1,
            direct: self.start_direct,
        });
        out.extend(self.via_waypoints.iter().cloned());
        out.push(WaypointPt::new(end.0, end.1));
        out
    }

    /// Copies the planner inputs (`wpts` is `[start, ...vias, end]`) into this leg and
    /// flags the saved route as outdated if any of them changed.
    pub fn update_from_editor(
        &mut self,
        wpts: &[WaypointPt],
        profile: String,
        custom_profile_id: Option<String>,
        param_overrides: HashMap<String, String>,
        alternative_idx: u8,
    ) {
        let mut changed = replace_if_changed(&mut self.profile, profile)
            | replace_if_changed(&mut self.custom_profile_id, custom_profile_id)
            | replace_if_changed(&mut self.param_overrides, param_overrides)
            | replace_if_changed(&mut self.alternative_idx, alternative_idx);
        if let [start, vias @ .., _end] = wpts {
            changed |= replace_if_changed(&mut self.start_direct, start.direct)
                | replace_if_changed(&mut self.via_waypoints, vias.to_vec());
        }
        self.route_outdated |= changed;
    }

    pub fn set_route(&mut self, route: Arc<ComputedRoute>) {
        self.route = Some(route);
        self.route_outdated = false;
        self.error = None;
    }

    pub fn clear_route(&mut self) {
        self.route = None;
        self.route_outdated = false;
    }
}

/// What one "remove" or "clear" in the race planner took away, kept so it can be undone.
#[derive(Debug, Clone)]
pub struct RemovedParcours {
    pub what: String,
    /// Removed segments with the position they had.
    pub segments: Vec<(usize, ParcoursSegment)>,
    pub legs: HashMap<FreeLegKey, SavedFreeLeg>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RaceTotals {
    pub segment_count: usize,
    pub total_legs: usize,
    pub routed_legs: usize,
    pub mandatory_distance_m: i32,
    pub mandatory_ascent_m: i32,
    pub free_distance_m: i32,
    pub free_ascent_m: i32,
    pub free_time_s: i32,
}

impl RaceTotals {
    pub fn total_distance_m(&self) -> i32 {
        self.mandatory_distance_m.saturating_add(self.free_distance_m)
    }

    pub fn total_ascent_m(&self) -> i32 {
        self.mandatory_ascent_m.saturating_add(self.free_ascent_m)
    }
}

pub fn compute_race_totals(
    segments: &[ParcoursSegment],
    free_legs: &HashMap<FreeLegKey, SavedFreeLeg>,
) -> RaceTotals {
    let mut totals = RaceTotals {
        segment_count: segments.len(),
        total_legs: segments.len().saturating_sub(1),
        ..RaceTotals::default()
    };

    for seg in segments {
        totals.mandatory_distance_m = totals.mandatory_distance_m.saturating_add(seg.distance_m);
        totals.mandatory_ascent_m = totals.mandatory_ascent_m.saturating_add(seg.ascent_m);
    }

    for pair in segments.windows(2) {
        let key = (pair[0].id, pair[1].id);
        if let Some(leg) = free_legs.get(&key)
            && let Some(ref r) = leg.route
        {
            totals.routed_legs += 1;
            totals.free_distance_m = totals.free_distance_m.saturating_add(r.distance_m);
            totals.free_ascent_m = totals.free_ascent_m.saturating_add(r.filtered_ascend_m);
            totals.free_time_s = totals.free_time_s.saturating_add(r.total_time_s);
        }
    }

    totals
}

/// Computes cumulative haversine distance and hysteresis-filtered ascent/descent (3 m threshold)
/// for a sequence of GPX track points.
pub fn compute_track_stats(points: &[GpxTrackPoint]) -> (i32, i32, i32) {
    if points.len() < 2 {
        return (0, 0, 0);
    }
    let mut dist_m = 0.0f64;
    for pair in points.windows(2) {
        dist_m += haversine_m(pair[0].lon, pair[0].lat, pair[1].lon, pair[1].lat);
    }

    // Hysteresis filter (3 m) matches cycling GPS / BRouter filtered ascend behavior
    // and prevents noisy GPS tracks from inflating ascent totals.
    const THRESHOLD_M: f64 = 3.0;
    let mut ascent = 0.0f64;
    let mut descent = 0.0f64;
    let mut ref_ele: Option<f64> = None;

    for pt in points {
        let Some(e) = pt.ele else {
            continue;
        };
        match ref_ele {
            None => ref_ele = Some(e),
            Some(r) => {
                let diff = e - r;
                if diff >= THRESHOLD_M {
                    ascent += diff;
                    ref_ele = Some(e);
                } else if diff <= -THRESHOLD_M {
                    descent += -diff;
                    ref_ele = Some(e);
                }
            }
        }
    }

    (
        dist_m.round() as i32,
        ascent.round() as i32,
        descent.round() as i32,
    )
}

fn strip_gpx_extension(filename: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let trimmed = if base.len() > 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".gpx")
    {
        &base[..base.len() - 4]
    } else {
        base
    };
    let clean = trimmed.trim();
    if clean.is_empty() {
        "Parcours".to_owned()
    } else {
        clean.to_owned()
    }
}

fn unescape_xml(s: &str) -> String {
    let s = s.trim();
    let s = s
        .strip_prefix("<![CDATA[")
        .and_then(|inner| inner.strip_suffix("]]>"))
        .unwrap_or(s);
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    let hex = &entity[2..];
                    (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| u32::from_str_radix(hex, 16).ok())
                        .flatten()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    let dec = &entity[1..];
                    (!dec.is_empty() && dec.bytes().all(|b| b.is_ascii_digit()))
                        .then(|| dec.parse::<u32>().ok())
                        .flatten()
                        .and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn extract_tag_slice<'a>(xml: &'a str, open_tag: &str, close_tag: &str) -> Option<&'a str> {
    let start = xml.find(open_tag)? + open_tag.len();
    let rest = &xml[start..];
    let end = rest.find(close_tag)?;
    Some(&rest[..end])
}

fn extract_tag_text(xml: &str, open_tag: &str, close_tag: &str) -> Option<String> {
    let raw = extract_tag_slice(xml, open_tag, close_tag)?;
    let text = unescape_xml(raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn extract_ele_value(inner: &str) -> Option<f64> {
    let raw = extract_tag_slice(inner, "<ele>", "</ele>")?.trim();
    if raw.is_empty() {
        return None;
    }
    let val = if !raw.contains('&') && !raw.starts_with("<![CDATA[") {
        raw.parse::<f64>().ok()
    } else {
        unescape_xml(raw).trim().parse::<f64>().ok()
    };
    val.filter(|v| v.is_finite())
}

fn extract_gpx_track_name(xml: &str) -> Option<String> {
    for (open, inner_stop, close) in [
        ("<trk", Some("<trkseg"), "</trk>"),
        ("<rte", Some("<rtept"), "</rte>"),
        ("<metadata", None, "</metadata>"),
    ] {
        if let Some(pos) = xml.find(open) {
            let after = &xml[pos..];
            let limit = inner_stop
                .and_then(|s| after.find(s))
                .or_else(|| after.find(close))
                .unwrap_or(after.len());
            if let Some(name) = extract_tag_text(&after[..limit], "<name>", "</name>") {
                return Some(name);
            }
        }
    }
    None
}

fn extract_xml_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let name_bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = &bytes[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let val_end = i;
        i += 1;
        if key == name_bytes {
            return Some(attrs[val_start..val_end].trim());
        }
    }
    None
}

/// Parses a GPX XML document into a `ParsedGpxTrack`, extracting `<trkpt>`, `<rtept>`, or `<wpt>`
/// coordinates plus optional `<ele>` values and track name.
pub fn parse_gpx_track(xml: &str, filename: &str) -> Result<ParsedGpxTrack, String> {
    let mut points = Vec::new();
    for (open_prefix, close_tag) in [
        ("<trkpt", "</trkpt>"),
        ("<rtept", "</rtept>"),
        ("<wpt", "</wpt>"),
    ] {
        let mut rest = xml;
        while let Some(pos) = rest.find(open_prefix) {
            let after = &rest[pos + open_prefix.len()..];
            // Ensure tag boundary (whitespace or `>`) so `<wpt` doesn't match `<wptx>`
            if !after
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            {
                rest = after;
                continue;
            }
            let Some(end) = after.find('>') else {
                break;
            };
            let raw_attrs = &after[..end];
            let self_closing = raw_attrs.trim_end().ends_with('/');
            let attrs = raw_attrs.trim_end().trim_end_matches('/');

            let after_open = &after[end + 1..];
            let (ele, next_rest) = if self_closing {
                (None, after_open)
            } else if let Some(close_pos) = after_open.find(close_tag) {
                let inner = &after_open[..close_pos];
                let ele = extract_ele_value(inner);
                (ele, &after_open[close_pos + close_tag.len()..])
            } else {
                (None, after_open)
            };

            if let (Some(lat), Some(lon)) =
                (extract_xml_attr(attrs, "lat"), extract_xml_attr(attrs, "lon"))
                && let (Ok(lat_f), Ok(lon_f)) = (lat.parse::<f64>(), lon.parse::<f64>())
                && is_valid_lon_lat(lon_f, lat_f)
            {
                points.push(GpxTrackPoint {
                    lon: lon_f,
                    lat: lat_f,
                    ele,
                });
            }
            rest = next_rest;
        }
        if !points.is_empty() {
            break;
        }
    }

    if points.len() < 2 {
        return Err(format!("No GPX track/route points found in {filename}"));
    }

    let (distance_m, ascent_m, descent_m) = compute_track_stats(&points);
    let name = extract_gpx_track_name(xml).unwrap_or_else(|| strip_gpx_extension(filename));

    Ok(ParsedGpxTrack {
        name,
        points,
        distance_m,
        ascent_m,
        descent_m,
    })
}

/// Natural filename comparator so `2_Peak.gpx` sorts before `10_Finish.gpx`.
pub fn natural_filename_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut i = 0;
    let mut j = 0;
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let i0 = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let j0 = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let a_digits = &ab[i0..i];
            let b_digits = &bb[j0..j];
            let a_trim = a_digits
                .iter()
                .position(|&c| c != b'0')
                .map_or(&b"0"[..], |pos| &a_digits[pos..]);
            let b_trim = b_digits
                .iter()
                .position(|&c| c != b'0')
                .map_or(&b"0"[..], |pos| &b_digits[pos..]);
            match a_trim
                .len()
                .cmp(&b_trim.len())
                .then_with(|| a_trim.cmp(b_trim))
            {
                Ordering::Equal => {
                    // Prefer shorter zero-padding deterministically if values match
                    if a_digits.len() != b_digits.len() {
                        return a_digits.len().cmp(&b_digits.len());
                    }
                }
                ord => return ord,
            }
        } else {
            let ca = ab[i].to_ascii_lowercase();
            let cb = bb[j].to_ascii_lowercase();
            match ca.cmp(&cb) {
                Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
                ord => return ord,
            }
        }
    }
    ab.len().cmp(&bb.len()).then_with(|| a.cmp(b))
}

fn write_trkpt(out: &mut String, lat: f64, lon: f64, ele: Option<f64>) {
    match ele {
        Some(e) if e.is_finite() => {
            let _ = writeln!(
                out,
                "      <trkpt lat=\"{lat:.6}\" lon=\"{lon:.6}\"><ele>{e:.2}</ele></trkpt>"
            );
        }
        _ => {
            let _ = writeln!(out, "      <trkpt lat=\"{lat:.6}\" lon=\"{lon:.6}\" />");
        }
    }
}

fn write_wpt(out: &mut String, lat: f64, lon: f64, name: &str, sym: Option<&str>) {
    let name_xml = escape_xml10(name);
    match sym {
        Some(s) => {
            let _ = writeln!(
                out,
                "  <wpt lat=\"{lat:.6}\" lon=\"{lon:.6}\"><name>{name_xml}</name><sym>{s}</sym></wpt>"
            );
        }
        None => {
            let _ = writeln!(
                out,
                "  <wpt lat=\"{lat:.6}\" lon=\"{lon:.6}\"><name>{name_xml}</name></wpt>"
            );
        }
    }
}

fn write_gpx_document(
    title: &str,
    est_pts: usize,
    write_wpts: impl FnOnce(&mut String),
    write_trkpts: impl FnOnce(&mut String),
) -> String {
    let title_xml = escape_xml10(title);
    let mut out = String::with_capacity(est_pts * 72 + 1024);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<gpx xmlns=\"http://www.topografix.com/GPX/1/1\" version=\"1.1\" creator=\"BRouter.rs Ultra-Cycling Planner\">\n");
    let _ = writeln!(out, "  <metadata><name>{title_xml}</name></metadata>");
    write_wpts(&mut out);
    out.push_str("  <trk>\n");
    let _ = writeln!(out, "    <name>{title_xml}</name>");
    out.push_str("    <trkseg>\n");
    write_trkpts(&mut out);
    out.push_str("    </trkseg>\n");
    out.push_str("  </trk>\n");
    out.push_str("</gpx>\n");
    out
}

#[derive(Clone, Copy)]
pub enum PinPlacement {
    Original,
    OnRoute,
}

/// Use the displayed track for manual imports, even if the routing server is unavailable.
pub fn export_course_gpx(
    title: &str,
    route: &ComputedRoute,
    pins: &[PinnedPoi],
    placement: PinPlacement,
) -> String {
    write_gpx_document(
        title,
        route.points.len(),
        |out| match placement {
            PinPlacement::Original => {
                for pin in pins {
                    write_wpt(out, pin.lat, pin.lon, &pin.name, None);
                }
            }
            PinPlacement::OnRoute => write_course_reminders(out, route, pins),
        },
        |out| {
            for pt in &route.points {
                write_trkpt(out, pt.lat, pt.lon, pt.ele);
            }
        },
    )
}

// Garmin Connect can skip waypoints away from the track. Place reminders on
// the course without moving the actual pins or adding detours.
fn write_course_reminders(out: &mut String, route: &ComputedRoute, pins: &[PinnedPoi]) {
    let route_index = RouteProjectionIndex::new(&route.points);
    let mut reminders: Vec<_> = pins
        .iter()
        .filter_map(|pin| route_index.project(pin.lon, pin.lat).map(|pos| (pos, pin)))
        .collect();
    reminders.sort_by(|(a, _), (b, _)| a.cum_dist_m.total_cmp(&b.cum_dist_m));

    for (pos, pin) in reminders {
        let _ = writeln!(
            out,
            r#"  <wpt lat="{:.6}" lon="{:.6}"><name>{}</name><desc>Place is {:.0} m off course (straight line). Original location: {:.6}, {:.6}</desc><type>poi</type></wpt>"#,
            pos.lat, pos.lon, escape_xml10(&pin.name),
            pos.off_route_m, pin.lat, pin.lon,
        );
    }
}

/// Generates a standards-compliant GPX 1.1 document for a single routed free leg.
pub fn export_free_leg_gpx(
    leg_index_1based: usize,
    from_name: &str,
    to_name: &str,
    route: &ComputedRoute,
) -> String {
    let title = format!("Leg {leg_index_1based}: {from_name} -> {to_name}");
    write_gpx_document(
        &title,
        route.points.len(),
        |out| {
            if let Some(first) = route.points.first() {
                write_wpt(
                    out,
                    first.lat,
                    first.lon,
                    &format!("Leg {leg_index_1based} Start ({from_name} End)"),
                    None,
                );
            }
            if let Some(last) = route.points.last() {
                write_wpt(
                    out,
                    last.lat,
                    last.lon,
                    &format!("Leg {leg_index_1based} End ({to_name} Start)"),
                    None,
                );
            }
        },
        |out| {
            for pt in &route.points {
                write_trkpt(out, pt.lat, pt.lon, pt.ele);
            }
        },
    )
}

/// Generates a stitched full-race GPX 1.1 document combining all mandatory parcours segments
/// and routed free legs in race order into a single continuous `<trk><trkseg>` (ideal for
/// Garmin/Wahoo/Karoo bike computers), annotated with `<wpt>` boundary markers for each parcours.
pub fn export_stitched_race_gpx(
    race_name: &str,
    segments: &[ParcoursSegment],
    free_legs: &HashMap<FreeLegKey, SavedFreeLeg>,
) -> String {
    let est_pts: usize = segments.iter().map(|s| s.points.len()).sum::<usize>()
        + segments
            .windows(2)
            .filter_map(|p| free_legs.get(&(p[0].id, p[1].id)))
            .filter_map(|l| l.route.as_ref())
            .map(|r| r.points.len())
            .sum::<usize>();

    write_gpx_document(
        race_name,
        est_pts,
        |out| {
            // Add parcours start/end waypoints so bike computers alert on mandatory section boundaries
            for (idx, seg) in segments.iter().enumerate() {
                let num = idx + 1;
                if let Some(first) = seg.points.first() {
                    write_wpt(
                        out,
                        first.lat,
                        first.lon,
                        &format!("P{num} Start: {}", seg.name),
                        Some("Flag, Blue"),
                    );
                }
                if let Some(last) = seg.points.last() {
                    write_wpt(
                        out,
                        last.lat,
                        last.lon,
                        &format!("P{num} End: {}", seg.name),
                        Some("Flag, Green"),
                    );
                }
            }
        },
        |out| {
            let mut last_written: Option<(f64, f64)> = None;
            let mut push_point = |lat: f64, lon: f64, ele: Option<f64>| {
                if let Some((prev_lon, prev_lat)) = last_written
                    && haversine_m(prev_lon, prev_lat, lon, lat) < 1.5
                {
                    return;
                }
                write_trkpt(out, lat, lon, ele);
                last_written = Some((lon, lat));
            };
            for (idx, seg) in segments.iter().enumerate() {
                for pt in seg.points.iter() {
                    push_point(pt.lat, pt.lon, pt.ele);
                }
                if let Some(next_seg) = segments.get(idx + 1)
                    && let Some(leg) = free_legs.get(&(seg.id, next_seg.id))
                    && let Some(ref route) = leg.route
                {
                    for pt in &route.points {
                        push_point(pt.lat, pt.lon, pt.ele);
                    }
                }
            }
        },
    )
}

/// Computes the combined geographic bounding box `(west, south, east, north)` covering all
/// visible parcours segments and routed free legs for `map_bridge::fit_geo_bounds`.
pub fn collect_race_fit_bounds(
    segments: &[ParcoursSegment],
    free_legs: &HashMap<FreeLegKey, SavedFreeLeg>,
) -> Option<(f64, f64, f64, f64)> {
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let mut extend = |b: (f64, f64, f64, f64)| {
        bounds = Some(match bounds {
            Some((w, s, e, n)) => (w.min(b.0), s.min(b.1), e.max(b.2), n.max(b.3)),
            None => b,
        });
    };
    for seg in segments.iter().filter(|s| s.visible) {
        if let Some(b) = seg.geo_bounds() {
            extend(b);
        }
    }
    for pair in segments.windows(2) {
        if let Some(leg) = free_legs.get(&(pair[0].id, pair[1].id))
            && let Some(ref r) = leg.route
            && let Some(b) = r.geo_bounds()
        {
            extend(b);
        }
    }
    bounds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::RoutePoint;

    fn sample_route(pts: &[(f64, f64, f64)], dist_m: i32, asc_m: i32, time_s: i32) -> ComputedRoute {
        ComputedRoute {
            distance_m: dist_m,
            filtered_ascend_m: asc_m,
            total_time_s: time_s,
            bounds: None,
            slope_lat_lon: Vec::new(),
            slope_run_colors: Vec::new(),
            slope_run_counts: Vec::new(),
            points: pts
                .iter()
                .enumerate()
                .map(|(i, &(lon, lat, ele))| RoutePoint {
                    lon,
                    lat,
                    ele: Some(ele),
                    cum_dist_m: i as f64 * 100.0,
                    grade_pct: 0.0,
                })
                .collect(),
            message_rows: Vec::new(),
            highway_breakdown: Vec::new(),
            surface_breakdown: Vec::new(),
            attribute_spans: Vec::new(),
            surface_runs: crate::api::ColorRuns::default(),
            highway_runs: crate::api::ColorRuns::default(),
            climbs: Vec::new(),
        }
    }

    #[test]
    fn on_route_reminders_follow_course_order_and_preserve_original_places() {
        let route = sample_route(
            &[(9.0, 52.0, 72.75), (9.0, 52.0, 72.75), (9.01, 52.0, 74.25)],
            685,
            1,
            120,
        );
        let pin = |id: &str, lon| PinnedPoi {
            id: id.into(),
            name: "Bakery & Café".into(),
            lon,
            lat: 52.0008,
            category: crate::enrichment::PoiCategory::Cafe,
        };
        let pins = [pin("1", 9.008), pin("2", 9.002)];
        let gpx = export_course_gpx("A & B", &route, &pins, PinPlacement::OnRoute);
        let original = export_course_gpx("A & B", &route, &pins, PinPlacement::Original);
        assert!(original.contains(r#"<wpt lat="52.000800" lon="9.008000">"#));
        assert!(original.contains(r#"<wpt lat="52.000800" lon="9.002000">"#));
        assert_eq!(original.split_once("<trk>").unwrap().1, gpx.split_once("<trk>").unwrap().1);
        assert_eq!(gpx.matches("<wpt ").count(), 2);
        assert_eq!(gpx.matches("<name>Bakery &amp; Café</name>").count(), 2);
        assert_eq!(gpx.matches("89 m off course").count(), 2);
        assert!(gpx.contains("Original location: 52.000800, 9.002000"));
        let early = gpx.find(r#"<wpt lat="52.000000" lon="9.002000">"#).unwrap();
        let late = gpx.find(r#"<wpt lat="52.000000" lon="9.008000">"#).unwrap();
        assert!(early < late);
        let parsed = parse_gpx_track(&gpx, "route.gpx").unwrap();
        assert_eq!(parsed.points.len(), route.points.len());
        for (pt, original) in parsed.points.iter().zip(&route.points) {
            assert_eq!((pt.lon, pt.lat, pt.ele), (original.lon, original.lat, original.ele));
        }
    }

    #[test]
    fn projection_uses_the_short_segment_across_the_date_line() {
        let route = sample_route(&[(179.99, 2.0, 0.0), (-179.99, 2.0, 0.0)], 2225, 0, 300);
        let point = crate::enrichment::project_onto_route(&route.points, -179.995, 2.001).unwrap();
        assert!((point.lon + 179.995).abs() < 1e-8);
        assert!((point.lat - 2.0).abs() < 1e-8);
        assert!((point.off_route_m - 111.32).abs() < 0.01);
    }

    #[test]
    fn parse_gpx_track_extracts_name_elevation_and_stats() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <gpx version="1.1">
          <trk>
            <name>Startparcour &amp; Vienna</name>
            <trkseg>
              <trkpt lat="48.2082" lon="16.3738"><ele>170.0</ele></trkpt>
              <trkpt lat="48.2100" lon="16.3800"><ele>185.0</ele></trkpt>
              <trkpt lat="48.2120" lon="16.3900"><ele>178.0</ele></trkpt>
            </trkseg>
          </trk>
        </gpx>"#;
        let parsed = parse_gpx_track(xml, "01_start.gpx").expect("parse gpx");
        assert_eq!(parsed.name, "Startparcour & Vienna");
        assert_eq!(parsed.points.len(), 3);
        assert_eq!(parsed.points[0].ele, Some(170.0));
        assert_eq!(parsed.ascent_m, 15);
        assert_eq!(parsed.descent_m, 7);
        assert!(parsed.distance_m > 1000 && parsed.distance_m < 2000);
    }

    #[test]
    fn parse_gpx_track_falls_back_to_filename_and_handles_self_closing() {
        let xml = r#"<gpx><rte><rtept lat='46.5' lon='10.4'/><rtept lat="46.6" lon="10.5"/></rte></gpx>"#;
        let parsed = parse_gpx_track(xml, "02_Peak_1_Stelvio.gpx").expect("parse rte");
        assert_eq!(parsed.name, "02_Peak_1_Stelvio");
        assert_eq!(parsed.points.len(), 2);
        assert_eq!(parsed.points[0].ele, None);
        assert_eq!(parsed.ascent_m, 0);
        assert!(parsed.distance_m > 10_000);
    }

    #[test]
    fn natural_filename_sort_orders_numeric_prefixes() {
        let mut names = vec![
            "10_Finish.gpx",
            "2_Peak1.gpx",
            "1_Start.gpx",
            "3_Peak2.gpx",
        ];
        names.sort_by(|a, b| natural_filename_cmp(a, b));
        assert_eq!(
            names,
            vec!["1_Start.gpx", "2_Peak1.gpx", "3_Peak2.gpx", "10_Finish.gpx"]
        );
    }

    #[test]
    fn race_totals_and_stitched_gpx_combine_mandatory_and_routed_legs() {
        let seg1_pts: Arc<[GpxTrackPoint]> = Arc::from(vec![
            GpxTrackPoint { lon: 16.37, lat: 48.20, ele: Some(170.0) },
            GpxTrackPoint { lon: 16.30, lat: 48.18, ele: Some(210.0) },
        ]);
        let seg1 = ParcoursSegment {
            id: 1,
            name: "Start <Vienna>".into(),
            points: seg1_pts,
            distance_m: 10_000,
            ascent_m: 120,
            descent_m: 80,
            color: PARCOURS_PALETTE[0],
            visible: true,
        };
        let seg2_pts: Arc<[GpxTrackPoint]> = Arc::from(vec![
            GpxTrackPoint { lon: 10.45, lat: 46.52, ele: Some(1200.0) },
            GpxTrackPoint { lon: 10.46, lat: 46.53, ele: Some(2758.0) },
        ]);
        let seg2 = ParcoursSegment {
            id: 2,
            name: "Peak 1".into(),
            points: seg2_pts,
            distance_m: 25_000,
            ascent_m: 1558,
            descent_m: 0,
            color: PARCOURS_PALETTE[1],
            visible: true,
        };
        let mut leg = SavedFreeLeg::new("fastbike".into(), None, HashMap::new());
        // Include duplicate junction points to verify deduplication
        leg.route = Some(Arc::new(sample_route(
            &[
                (16.30, 48.18, 210.0),
                (13.00, 47.20, 600.0),
                (10.45, 46.52, 1200.0),
            ],
            500_000,
            4200,
            72_000,
        )));
        let mut legs = HashMap::new();
        legs.insert((1, 2), leg);

        let totals = compute_race_totals(&[seg1.clone(), seg2.clone()], &legs);
        assert_eq!(totals.segment_count, 2);
        assert_eq!(totals.total_legs, 1);
        assert_eq!(totals.routed_legs, 1);
        assert_eq!(totals.mandatory_distance_m, 35_000);
        assert_eq!(totals.free_distance_m, 500_000);
        assert_eq!(totals.total_distance_m(), 535_000);
        assert_eq!(totals.total_ascent_m(), 5878);

        let stitched = export_stitched_race_gpx("Three Peaks Race", &[seg1, seg2], &legs);
        assert!(stitched.contains("<name>Three Peaks Race</name>"));
        assert!(stitched.contains("P1 Start: Start &lt;Vienna&gt;"));
        assert!(stitched.contains("P2 End: Peak 1"));
        // 2 pts (seg1) + 1 unique middle pt (leg) + 2 pts (seg2) = 5 trkpts (junction duplicates skipped)
        assert_eq!(stitched.matches("<trkpt ").count(), 5);
    }

    #[test]
    fn export_free_leg_gpx_escapes_xml_and_writes_points() {
        let route = sample_route(
            &[(8.68, 50.11, 110.0), (8.69, 50.12, 125.0)],
            1500,
            15,
            300,
        );
        let gpx = export_free_leg_gpx(1, "Start & Go", "Peak #1", &route);
        assert!(gpx.contains("Leg 1: Start &amp; Go -&gt; Peak #1"));
        assert_eq!(gpx.matches("<trkpt ").count(), 2);
        assert_eq!(gpx.matches("<wpt ").count(), 2);
    }

    #[test]
    fn strip_gpx_extension_handles_multibyte_utf8_without_panicking() {
        assert_eq!(strip_gpx_extension("1_über"), "1_über");
        assert_eq!(strip_gpx_extension("1_über.gpx"), "1_über");
        assert_eq!(strip_gpx_extension("dir/2_café.GPX"), "2_café");
        assert_eq!(strip_gpx_extension("ü"), "ü");
        assert_eq!(strip_gpx_extension(".gpx"), ".gpx");
    }

    #[test]
    fn unescape_xml_avoids_double_unescape_and_decodes_numeric_entities() {
        assert_eq!(unescape_xml("&amp;lt;tag&amp;gt;"), "&lt;tag&gt;");
        assert_eq!(unescape_xml("&amp;#65;"), "&#65;");
        assert_eq!(unescape_xml("A&amp;B &lt;C&gt; &quot;D&quot; &apos;E&apos;"), "A&B <C> \"D\" 'E'");
        assert_eq!(unescape_xml("&#65;&#x42;&#X43; &#x2013;"), "ABC –");
        assert_eq!(unescape_xml("<![CDATA[raw &amp; text]]>"), "raw & text");
        assert_eq!(unescape_xml("a & b; &#999999999; &unknown;"), "a & b; &#999999999; &unknown;");
        assert_eq!(unescape_xml("&#+65; &#x+41; &#; &#x;"), "&#+65; &#x+41; &#; &#x;");
    }

    #[test]
    fn natural_filename_cmp_handles_numbers_longer_than_u128() {
        let a = format!("{}_a.gpx", "9".repeat(42));
        let b = format!("1{}_b.gpx", "0".repeat(42));
        assert_eq!(natural_filename_cmp(&a, &b), Ordering::Less);
        assert_eq!(natural_filename_cmp(&b, &a), Ordering::Greater);
        assert_eq!(natural_filename_cmp("01_a.gpx", "001_a.gpx"), Ordering::Less);
        assert_eq!(natural_filename_cmp("000_a.gpx", "0_a.gpx"), Ordering::Greater);
        assert_eq!(
            natural_filename_cmp("00010_a.gpx", "9_a.gpx"),
            Ordering::Greater
        );
    }

    #[test]
    fn extract_xml_attr_handles_quotes_whitespace_and_name_boundaries() {
        assert_eq!(extract_xml_attr(r#" lat="48.2082" lon="16.3738" "#, "lat"), Some("48.2082"));
        assert_eq!(extract_xml_attr(r#" lat='46.5' lon='10.4' "#, "lon"), Some("10.4"));
        assert_eq!(extract_xml_attr(r#" lat = " 50.11 " lon = '8.68' "#, "lat"), Some("50.11"));
        assert_eq!(extract_xml_attr(r#" flat="99.0" lat="48.2" "#, "lat"), Some("48.2"));
        assert_eq!(
            extract_xml_attr(r#" desc="lat='0.0'" lat="48.2" "#, "lat"),
            Some("48.2")
        );
        assert_eq!(extract_xml_attr(r#" lat="unterminated "#, "lat"), None);
        assert_eq!(extract_xml_attr(r#" lon="16.37" "#, "lat"), None);
    }
}

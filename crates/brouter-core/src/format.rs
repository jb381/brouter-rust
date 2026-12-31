//! Track formatters (GPX 1.1, GeoJSON, KML, CSV) matching BRouter's exact output schemas.

use std::fmt::Write;

use brouter_mapaccess::WaypointType;
use brouter_util::{RawCoord, write_escape_json, write_escape_xml10};

use crate::config::{OutputFormat, Poi, TurnInstructionMode};
use crate::track::{BROUTER_VERSION, MESSAGES_HEADER, OsmTrack, push_i32, push_i64, push_u32};

const MESSAGES_HEADER_JSON: &str = "          [\"Longitude\", \"Latitude\", \"Elevation\", \"Distance\", \"CostPerKm\", \"ElevCost\", \"TurnCost\", \"NodeCost\", \"InitialCost\", \"WayTags\", \"NodeTags\", \"Time\", \"Energy\"]";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Keep generated download names portable even for user-supplied profile and GPX names.
fn filename_component(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if out.len() == 96 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(out.trim_end_matches('-').len());
    if out.is_empty() { "route".into() } else { out }
}

/// Shared default for server attachments and in-browser exports. Keep the track title separate.
pub fn export_filename(
    label: &str,
    distance_m: i32,
    alternative_idx: u8,
    format: OutputFormat,
    variant: Option<&str>,
) -> String {
    let mut name = format!("brouter-{}-", filename_component(label));
    if distance_m < 1000 {
        let _ = write!(name, "{distance_m}m");
    } else {
        let _ = write!(name, "{:.1}km", f64::from(distance_m) / 1000.0);
    }
    if alternative_idx > 0 {
        let _ = write!(name, "-alt-{alternative_idx}");
    }
    if let Some(variant) = variant {
        name.push('-');
        name.push_str(&filename_component(variant));
    }
    format!("{name}.{}", format.extension())
}

pub fn format_track(track: &OsmTrack, format: OutputFormat) -> String {
    match format {
        OutputFormat::Gpx => format_gpx(track),
        OutputFormat::GeoJson => format_geojson(track),
        OutputFormat::Kml => format_kml(track),
        OutputFormat::Csv => format_csv(track),
    }
}

/// Formats `f32` to 3 decimal places matching `{:.3}` without invoking `core::fmt::float` on the hot path.
///
/// Exactness: every `f32` has a 24-bit significand and `1000 = 125 * 2^3` uses 7 bits, so
/// `f64::from(val) * 1000.0` (24 + 7 = 31 <= 53 significand bits) is exact with zero rounding
/// error for all finite `f32`, and `round_ties_even` matches Rust's `{:.3}` rounding rule.
#[inline]
fn write_f32_3dp(out: &mut String, val: f32) {
    if val.is_finite() && val.is_sign_positive() && val < 2_000_000.0 {
        let ms = (f64::from(val) * 1000.0).round_ties_even() as u32;
        let mut whole = ms / 1000;
        let mut frac = ms % 1000;
        let mut buf = [0u8; 16];
        let mut pos = buf.len();
        for _ in 0..3 {
            pos -= 1;
            buf[pos] = b'0' + (frac % 10) as u8;
            frac /= 10;
        }
        pos -= 1;
        buf[pos] = b'.';
        loop {
            pos -= 1;
            buf[pos] = b'0' + (whole % 10) as u8;
            whole /= 10;
            if whole == 0 {
                break;
            }
        }
        out.push_str(std::str::from_utf8(&buf[pos..]).unwrap_or(""));
    } else {
        let _ = write!(out, "{val:.3}");
    }
}

/// Formats quarter-meter `selev` as exact meters with 2 decimal places (`{:.2}`), without float formatting or allocation.
#[inline]
fn write_elev_meters(out: &mut String, selev: i16) {
    let abs = selev.unsigned_abs();
    let whole = abs >> 2;
    let frac = match abs & 3 {
        0 => ".00",
        1 => ".25",
        2 => ".50",
        _ => ".75",
    };
    if selev < 0 {
        out.push('-');
    }
    push_u32(out, u32::from(whole));
    out.push_str(frac);
}

/// Writes `s` into `out`, replacing TSV control chars (`\t`, `\n`, `\r`) with spaces and JSON-escaping
/// quotes, backslashes, and remaining control characters in a single chunked pass.
fn write_sanitized_json(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x20 || b == b'"' || b == b'\\' {
            if last < i {
                out.push_str(&s[last..i]);
            }
            match b {
                b'\t' | b'\n' | b'\r' => out.push(' '),
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                0x08 => out.push_str("\\b"),
                0x0C => out.push_str("\\f"),
                _ => {
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX_LOWER[(b >> 4) as usize],
                        HEX_LOWER[(b & 0x0F) as usize],
                    ];
                    out.push_str(std::str::from_utf8(&esc).unwrap_or(""));
                }
            }
            last = i + 1;
        }
    }
    if last < bytes.len() {
        out.push_str(&s[last..]);
    }
}

fn write_time_hms(out: &mut String, total_secs: i32) {
    let secs = total_secs.max(0);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        let _ = write!(out, "{h}h {m}m {s}s");
    } else if m > 0 {
        let _ = write!(out, "{m}m {s}s");
    } else {
        let _ = write!(out, "{s}s");
    }
}

fn write_energy_kwh(out: &mut String, joules: i32) {
    let kwh = f64::from(joules) / 3_600_000.0;
    let rounded = (kwh * 100.0).round() / 100.0;
    if rounded == 0.0 {
        out.push_str(".0kwh");
    } else {
        let _ = write!(out, "{rounded:.2}kwh");
    }
}

fn write_gpx_wpt(s: &mut String, coord: RawCoord, name: &str, wtype: &str) {
    s.push_str(" <wpt lon=\"");
    let _ = coord.write_lon(s);
    s.push_str("\" lat=\"");
    let _ = coord.write_lat(s);
    s.push_str("\">\n  <name>");
    let _ = write_escape_xml10(s, name);
    s.push_str("</name>\n  <type>");
    s.push_str(wtype);
    s.push_str("</type>\n </wpt>\n");
}

fn wp_type_label(wpt_type: WaypointType) -> &'static str {
    match wpt_type {
        WaypointType::Direct => "beeline",
        WaypointType::Meeting => "via",
        _ => "shaping",
    }
}

/// Caches the `YYYY-MM-DDT` date prefix across consecutive trackpoints falling on the same UTC day.
struct IsoTimeCache {
    last_day: i64,
    date_prefix: [u8; 24],
    date_len: usize,
}

impl IsoTimeCache {
    fn new() -> Self {
        Self {
            last_day: -1,
            date_prefix: [0u8; 24],
            date_len: 0,
        }
    }

    fn write_iso_time(&mut self, out: &mut String, offset_secs: i64) {
        let secs = offset_secs.max(0);
        let days = secs / 86_400;
        let tod = (secs % 86_400) as u32;
        let h = tod / 3_600;
        let m = (tod % 3_600) / 60;
        let sec = tod % 60;

        if days != self.last_day {
            // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01)
            let z = days + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z.rem_euclid(146_097) as u64;
            let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
            let y = yoe as i64 + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
            let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
            let year = y + i64::from(month <= 2);

            let mut year_digits = [0u8; 20];
            let mut ylen = 0usize;
            let mut yval = year.unsigned_abs();
            loop {
                year_digits[ylen] = b'0' + (yval % 10) as u8;
                ylen += 1;
                yval /= 10;
                if yval == 0 && ylen >= 4 {
                    break;
                }
            }
            let mut pos = 0usize;
            for k in (0..ylen).rev() {
                self.date_prefix[pos] = year_digits[k];
                pos += 1;
            }
            self.date_prefix[pos] = b'-';
            self.date_prefix[pos + 1] = b'0' + month / 10;
            self.date_prefix[pos + 2] = b'0' + month % 10;
            self.date_prefix[pos + 3] = b'-';
            self.date_prefix[pos + 4] = b'0' + d / 10;
            self.date_prefix[pos + 5] = b'0' + d % 10;
            self.date_prefix[pos + 6] = b'T';
            self.date_len = pos + 7;
            self.last_day = days;
        }

        out.push_str(std::str::from_utf8(&self.date_prefix[..self.date_len]).unwrap_or(""));
        let tod_buf = [
            b'0' + (h / 10) as u8,
            b'0' + (h % 10) as u8,
            b':',
            b'0' + (m / 10) as u8,
            b'0' + (m % 10) as u8,
            b':',
            b'0' + (sec / 10) as u8,
            b'0' + (sec % 10) as u8,
            b'Z',
        ];
        out.push_str(std::str::from_utf8(&tod_buf).unwrap_or(""));
    }
}

#[cfg(test)]
fn format_iso_time(offset_secs: i64) -> String {
    let mut s = String::with_capacity(20);
    IsoTimeCache::new().write_iso_time(&mut s, offset_secs);
    s
}

/// Formats an `OsmTrack` as GPX 1.1 matching `btools.router.FormatGpx`.
pub fn format_gpx(track: &OsmTrack) -> String {
    format_gpx_with_waypoints(track, &track.pois, true)
}

/// Select POIs and turn cues at download time without cloning the track or changing its directions.
pub fn format_gpx_with_waypoints(track: &OsmTrack, pois: &[Poi], include_turns: bool) -> String {
    let per_node = if track.show_time { 120 } else { 84 };
    let extra_wpts = pois.len()
        + usize::from(track.export_waypoints) * track.matched_waypoints.len()
        + usize::from(track.export_corrected_waypoints) * track.matched_waypoints.len()
        + if include_turns {
            track.voice_hints.as_ref().map_or(0, |v| {
                if v.turn_instruction_mode.writes_gpx_waypoints() {
                    v.list.len()
                } else {
                    0
                }
            })
        } else {
            0
        };
    let mut s = String::with_capacity(track.nodes.len() * per_node + extra_wpts * 144 + 1024);

    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- track-length = ");
    push_i32(&mut s, track.distance);
    s.push_str(" filtered ascend = ");
    push_i32(&mut s, track.ascend);
    s.push_str(" plain-ascend = ");
    push_i32(&mut s, track.plain_ascend);
    s.push_str(" cost=");
    push_i32(&mut s, track.cost);
    s.push_str(" energy=");
    write_energy_kwh(&mut s, track.energy);
    s.push_str(" time=");
    write_time_hms(&mut s, track.total_seconds());
    s.push_str(" -->\n<gpx \n xmlns=\"http://www.topografix.com/GPX/1/1\" \n xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \n xsi:schemaLocation=\"http://www.topografix.com/GPX/1/1 http://www.topografix.com/GPX/1/1/gpx.xsd\" \n creator=\"BRouter-");
    s.push_str(BROUTER_VERSION);
    s.push_str("\" version=\"1.1\">\n");

    for poi in pois {
        write_gpx_wpt(&mut s, poi.coord, &poi.name, "poi");
    }
    if track.export_waypoints {
        for wp in &track.matched_waypoints {
            write_gpx_wpt(&mut s, wp.waypoint, &wp.name, wp_type_label(wp.wpt_type));
        }
    }
    if track.export_corrected_waypoints {
        for wp in &track.matched_waypoints {
            if let Some(cp) = wp.corrected_point.or(wp.crosspoint) {
                write_gpx_wpt(&mut s, cp, &wp.name, "corrected");
            }
        }
    }

    // Turn instructions (mode-aware GPX formatting matching FormatGpx)
    if include_turns
        && let Some(vhl) = &track.voice_hints
        && vhl.turn_instruction_mode.writes_gpx_waypoints()
    {
        for hint in &vhl.list {
            let cmd = hint.cmd.written_for(vhl.turn_instruction_mode);
            s.push_str(" <wpt lon=\"");
            let _ = hint.coord.write_lon(&mut s);
            s.push_str("\" lat=\"");
            let _ = hint.coord.write_lat(&mut s);
            s.push_str("\">\n  <name>");
            let _ = cmd.write_human_label(hint.roundabout_exit, &mut s);
            s.push_str("</name>\n");
            match vhl.turn_instruction_mode {
                TurnInstructionMode::OsmAndStyle => {
                    let cmd = cmd.osmand_command();
                    s.push_str("  <desc>");
                    s.push_str(cmd);
                    s.push_str("</desc>\n  <type>");
                    s.push_str(cmd);
                    s.push_str("</type>\n");
                }
                TurnInstructionMode::LocusStyle => {
                    s.push_str("  <sym>");
                    push_i32(&mut s, cmd.locus_action(hint.roundabout_exit));
                    s.push_str("</sym>\n");
                }
                TurnInstructionMode::OruxStyle => {
                    s.push_str("  <sym>");
                    push_i32(&mut s, cmd.orux_action(hint.roundabout_exit));
                    s.push_str("</sym>\n");
                }
                _ => {
                    s.push_str("  <sym>");
                    s.push_str(cmd.symbol());
                    s.push_str("</sym>\n");
                }
            }
            s.push_str(" </wpt>\n");
        }
    }

    s.push_str(" <trk>\n  <name>");
    let _ = write_escape_xml10(&mut s, &track.name);
    s.push_str("</name>\n  <trkseg>\n");
    let mut iso_cache = IsoTimeCache::new();
    for node in &track.nodes {
        s.push_str("   <trkpt lon=\"");
        let _ = node.coord.write_lon(&mut s);
        s.push_str("\" lat=\"");
        let _ = node.coord.write_lat(&mut s);
        s.push_str("\">");
        if node.selev != i16::MIN {
            s.push_str("<ele>");
            write_elev_meters(&mut s, node.selev);
            s.push_str("</ele>");
        }
        if track.show_time {
            s.push_str("<time>");
            iso_cache.write_iso_time(&mut s, node.time() as i64);
            s.push_str("</time>");
        }
        s.push_str("</trkpt>\n");
    }
    s.push_str("  </trkseg>\n </trk>\n</gpx>\n");
    s
}

/// Formats an `OsmTrack` as GeoJSON matching `btools.router.FormatJson` (compatible with brouter-web & bikerouter).
pub fn format_geojson(track: &OsmTrack) -> String {
    let ti_mode = track
        .voice_hints
        .as_ref()
        .map_or(TurnInstructionMode::None, |v| v.turn_instruction_mode);
    let total_secs = track.total_seconds();
    let has_times = total_secs > 0;
    let voice_hint_count = track.voice_hints.as_ref().map_or(0, |v| v.list.len());
    let extra_feature_count = track.pois.len()
        + usize::from(track.export_waypoints) * track.matched_waypoints.len()
        + usize::from(track.export_corrected_waypoints) * track.matched_waypoints.len();
    let per_node = if has_times { 104 } else { 88 };

    let mut s = String::with_capacity(
        track.nodes.len() * per_node + voice_hint_count * 48 + extra_feature_count * 224 + 2048,
    );
    s.push_str("{\n");
    s.push_str("  \"type\": \"FeatureCollection\",\n");
    s.push_str("  \"features\": [\n");
    s.push_str("    {\n");
    s.push_str("      \"type\": \"Feature\",\n");
    s.push_str("      \"properties\": {\n");
    s.push_str("        \"creator\": \"BRouter-");
    s.push_str(BROUTER_VERSION);
    s.push_str("\",\n        \"name\": \"");
    let _ = write_escape_json(&mut s, &track.name);
    s.push_str("\",\n        \"track-length\": \"");
    push_i32(&mut s, track.distance);
    s.push_str("\",\n        \"filtered ascend\": \"");
    push_i32(&mut s, track.ascend);
    s.push_str("\",\n        \"plain-ascend\": \"");
    push_i32(&mut s, track.plain_ascend);
    s.push_str("\",\n        \"total-time\": \"");
    push_i32(&mut s, total_secs);
    s.push_str("\",\n        \"total-energy\": \"");
    push_i32(&mut s, track.energy);
    s.push_str("\",\n        \"cost\": \"");
    push_i32(&mut s, track.cost);
    s.push_str("\",\n");

    if let Some(vhl) = &track.voice_hints
        && !vhl.list.is_empty()
    {
        let include_geom = matches!(
            ti_mode,
            TurnInstructionMode::CommentStyle | TurnInstructionMode::CommentStyle2
        );
        s.push_str("        \"voicehints\": [\n");
        for (i, hint) in vhl.list.iter().enumerate() {
            let _ = write!(
                s,
                "          [{},{},{},{:.1},{}",
                hint.index_in_track,
                hint.cmd.written_for(ti_mode).json_index(),
                hint.roundabout_exit,
                hint.distance_to_next,
                hint.angle as i32
            );
            if include_geom {
                s.push_str(",\"");
                let _ = hint.write_geometry(&mut s);
                s.push('"');
            }
            if i + 1 < vhl.list.len() {
                s.push_str("],\n");
            } else {
                s.push_str("]\n");
            }
        }
        s.push_str("        ],\n");
    }

    // Aggregated messages table streamed directly without TSV round-trip or per-row allocations
    s.push_str("        \"messages\": [\n");
    s.push_str(MESSAGES_HEADER_JSON);
    track.for_each_aggregated_message(|row| {
        s.push_str(",\n          [\"");
        push_i64(&mut s, i64::from(row.lon) - i64::from(RawCoord::LON_OFFSET));
        s.push_str("\", \"");
        push_i64(&mut s, i64::from(row.lat) - i64::from(RawCoord::LAT_OFFSET));
        s.push_str("\", \"");
        push_i32(&mut s, row.elevation_meters_int());
        s.push_str("\", \"");
        push_i32(&mut s, row.linkdist);
        s.push_str("\", \"");
        push_i32(&mut s, row.cost_per_km());
        s.push_str("\", \"");
        push_i32(&mut s, row.linkelevationcost);
        s.push_str("\", \"");
        push_i32(&mut s, row.linkturncost);
        s.push_str("\", \"");
        push_i32(&mut s, row.linknodecost);
        s.push_str("\", \"");
        push_i32(&mut s, row.linkinitcost);
        s.push_str("\", \"");
        write_sanitized_json(&mut s, row.way_key_values);
        s.push_str("\", \"");
        if let Some(node_kv) = row.node_key_values {
            write_sanitized_json(&mut s, node_kv);
        }
        s.push_str("\", \"");
        push_i32(&mut s, row.time as i32);
        s.push_str("\", \"");
        push_i32(&mut s, row.energy as i32);
        s.push_str("\"]");
    });
    s.push('\n');

    let has_speed_profile = track.show_speed_profile && track.has_speed_profile();

    if has_times || has_speed_profile {
        s.push_str("        ],\n");
        if has_times {
            s.push_str("        \"times\": [");
            for (i, n) in track.nodes.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_f32_3dp(&mut s, n.time());
            }
            if has_speed_profile {
                s.push_str("],\n");
            } else {
                s.push_str("]\n");
            }
        }
        if has_speed_profile {
            s.push_str("        \"speedprofile\": [\n");
            let mut first = true;
            track.for_each_speed_profile(|row| {
                if !first {
                    s.push_str(",\n");
                }
                first = false;
                s.push_str("          [");
                push_i32(&mut s, row[0]);
                s.push_str(", ");
                push_i32(&mut s, row[1]);
                s.push_str(", ");
                push_i32(&mut s, row[2]);
                s.push_str(", ");
                push_i32(&mut s, row[3]);
                s.push_str(", ");
                push_i32(&mut s, row[4]);
                s.push_str(", ");
                push_i32(&mut s, row[5]);
                s.push(']');
            });
            s.push_str("\n        ]\n");
        }
    } else {
        s.push_str("        ]\n");
    }

    s.push_str("      },\n");
    s.push_str("      \"geometry\": {\n");
    s.push_str("        \"type\": \"LineString\",\n");
    s.push_str("        \"coordinates\": [\n");
    let last_idx = track.nodes.len().saturating_sub(1);
    for (i, n) in track.nodes.iter().enumerate() {
        s.push_str("          [");
        let _ = n.coord.write_lon(&mut s);
        s.push_str(", ");
        let _ = n.coord.write_lat(&mut s);
        if n.selev != i16::MIN {
            s.push_str(", ");
            write_elev_meters(&mut s, n.selev);
        }
        if i < last_idx {
            s.push_str("],\n");
        } else {
            s.push_str("]\n");
        }
    }
    s.push_str("        ]\n");
    s.push_str("      }\n");

    let mut wrote_extra = false;
    let mut emit_point = |s: &mut String, kind: &str, name: &str, coord: RawCoord, selev: i16| {
        if !wrote_extra {
            s.push_str("    },\n");
            wrote_extra = true;
        } else {
            s.push_str(",\n");
        }
        write_point_feature(s, kind, name, coord, selev);
    };

    for poi in &track.pois {
        emit_point(&mut s, "poi", &poi.name, poi.coord, poi.selev);
    }
    if track.export_waypoints {
        for wp in &track.matched_waypoints {
            emit_point(&mut s, wp_type_label(wp.wpt_type), &wp.name, wp.waypoint, i16::MIN);
        }
    }
    if track.export_corrected_waypoints {
        for wp in &track.matched_waypoints {
            if let Some(cp) = wp.corrected_point.or(wp.crosspoint) {
                emit_point(&mut s, "corrected", &wp.name, cp, i16::MIN);
            }
        }
    }

    if wrote_extra {
        s.push('\n');
    } else {
        s.push_str("    }\n");
    }

    s.push_str("  ]\n");
    s.push_str("}\n");
    s
}

fn write_point_feature(s: &mut String, kind: &str, name: &str, coord: RawCoord, selev: i16) {
    s.push_str("    {\n      \"type\": \"Feature\",\n      \"properties\": {\n        \"name\": \"");
    let _ = write_escape_json(s, name);
    s.push_str("\",\n        \"type\": \"");
    s.push_str(kind);
    s.push_str("\"\n      },\n      \"geometry\": {\n        \"type\": \"Point\",\n        \"coordinates\": [");
    let _ = coord.write_lon(s);
    s.push_str(", ");
    let _ = coord.write_lat(s);
    if selev != i16::MIN {
        s.push_str(", ");
        write_elev_meters(s, selev);
    }
    s.push_str("]\n      }\n    }");
}

fn write_kml_folder<'a>(
    s: &mut String,
    title: &str,
    items: impl Iterator<Item = (&'a str, RawCoord, i16)>,
) {
    let mut iter = items.peekable();
    if iter.peek().is_none() {
        return;
    }
    s.push_str("    <Folder>\n      <name>");
    s.push_str(title);
    s.push_str("</name>\n");
    for (name, coord, selev) in iter {
        s.push_str("      <Placemark>\n        <name>");
        let _ = write_escape_xml10(s, name);
        s.push_str("</name>\n        <Point><coordinates>");
        let _ = coord.write_lon(s);
        s.push(',');
        let _ = coord.write_lat(s);
        if selev != i16::MIN {
            s.push(',');
            write_elev_meters(s, selev);
        }
        s.push_str("</coordinates></Point>\n      </Placemark>\n");
    }
    s.push_str("    </Folder>\n");
}

/// Formats an `OsmTrack` as KML 2.2 matching `btools.router.FormatKml`.
pub fn format_kml(track: &OsmTrack) -> String {
    let extra_pts = track.pois.len()
        + usize::from(track.export_waypoints) * track.matched_waypoints.len()
        + usize::from(track.export_corrected_waypoints) * track.matched_waypoints.len();
    let mut s = String::with_capacity(track.nodes.len() * 44 + extra_pts * 144 + 512);
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<kml xmlns=\"http://www.opengis.net/kml/2.2\">\n");
    s.push_str("  <Document>\n    <name>");
    let _ = write_escape_xml10(&mut s, &track.name);
    s.push_str("</name>\n    <Placemark>\n      <name>");
    let _ = write_escape_xml10(&mut s, &track.name);
    s.push_str("</name>\n      <LineString>\n        <tessellate>1</tessellate>\n        <coordinates>\n");
    for n in &track.nodes {
        s.push_str("          ");
        let _ = n.coord.write_lon(&mut s);
        s.push(',');
        let _ = n.coord.write_lat(&mut s);
        if n.selev != i16::MIN {
            s.push(',');
            write_elev_meters(&mut s, n.selev);
        }
        s.push('\n');
    }
    s.push_str("        </coordinates>\n      </LineString>\n    </Placemark>\n");

    write_kml_folder(
        &mut s,
        "POIs",
        track.pois.iter().map(|p| (p.name.as_str(), p.coord, p.selev)),
    );
    if track.export_waypoints {
        write_kml_folder(
            &mut s,
            "Waypoints",
            track
                .matched_waypoints
                .iter()
                .map(|w| (w.name.as_str(), w.waypoint, i16::MIN)),
        );
    }
    if track.export_corrected_waypoints {
        write_kml_folder(
            &mut s,
            "CorrectedWaypoints",
            track.matched_waypoints.iter().filter_map(|w| {
                w.corrected_point
                    .or(w.crosspoint)
                    .map(|cp| (w.name.as_str(), cp, i16::MIN))
            }),
        );
    }

    s.push_str("  </Document>\n");
    s.push_str("</kml>\n");
    s
}

/// Formats an `OsmTrack` as TSV/CSV message table matching `btools.router.FormatCsv`.
pub fn format_csv(track: &OsmTrack) -> String {
    let mut s = String::with_capacity((track.nodes.len() * 28).max(1024));
    s.push_str(MESSAGES_HEADER);
    s.push('\n');
    track.for_each_aggregated_message(|row| {
        row.write_tsv_row(&mut s);
        s.push('\n');
    });
    s
}

/// Formats one or more snapped info/elevation waypoints as GPX 1.1 `<wpt>` elements.
pub fn format_waypoints_gpx(items: &[(&str, RawCoord, i16, Option<&str>)]) -> String {
    let mut s = String::with_capacity(items.len() * 144 + 160);
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gpx xmlns=\"http://www.topografix.com/GPX/1/1\" creator=\"BRouter-");
    s.push_str(BROUTER_VERSION);
    s.push_str("\" version=\"1.1\">\n");
    for &(name, coord, selev, desc) in items {
        s.push_str(" <wpt lon=\"");
        let _ = coord.write_lon(&mut s);
        s.push_str("\" lat=\"");
        let _ = coord.write_lat(&mut s);
        s.push_str("\">\n");
        if selev != i16::MIN {
            s.push_str("  <ele>");
            write_elev_meters(&mut s, selev);
            s.push_str("</ele>\n");
        }
        s.push_str("  <name>");
        let _ = write_escape_xml10(&mut s, name);
        s.push_str("</name>\n");
        if let Some(d) = desc {
            s.push_str("  <desc>");
            let _ = write_escape_xml10(&mut s, d);
            s.push_str("</desc>\n");
        }
        s.push_str(" </wpt>\n");
    }
    s.push_str("</gpx>\n");
    s
}

/// Formats one or more snapped info/elevation waypoints as a GeoJSON `FeatureCollection`.
pub fn format_waypoints_geojson(items: &[(&str, RawCoord, i16, Option<&str>)]) -> String {
    let mut s = String::with_capacity(items.len() * 224 + 64);
    s.push_str("{\n  \"type\": \"FeatureCollection\",\n  \"features\": [\n");
    for (idx, &(name, coord, selev, desc)) in items.iter().enumerate() {
        s.push_str("    {\n      \"type\": \"Feature\",\n      \"properties\": {\n        \"creator\": \"BRouter-");
        s.push_str(BROUTER_VERSION);
        s.push_str("\",\n        \"name\": \"");
        let _ = write_escape_json(&mut s, name);
        s.push_str("\",\n        \"type\": \"info\"");
        if let Some(d) = desc {
            s.push_str(",\n        \"message\": \"");
            let _ = write_escape_json(&mut s, d);
            s.push('"');
        }
        s.push_str("\n      },\n      \"geometry\": {\n        \"type\": \"Point\",\n        \"coordinates\": [");
        let _ = coord.write_lon(&mut s);
        s.push_str(", ");
        let _ = coord.write_lat(&mut s);
        if selev != i16::MIN {
            s.push_str(", ");
            write_elev_meters(&mut s, selev);
        }
        s.push_str("]\n      }\n    }");
        if idx + 1 < items.len() {
            s.push(',');
        }
        s.push('\n');
    }
    s.push_str("  ]\n}\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::{MessageData, PathElement};

    #[test]
    fn download_names_distinguish_routes_and_variants() {
        assert_eq!(
            export_filename("Gravel_Bike", 42_321, 2, OutputFormat::Gpx, Some("turns")),
            "brouter-gravel-bike-42.3km-alt-2-turns.gpx"
        );
        assert_eq!(
            export_filename(" ../Road & Trail! ", 980, 0, OutputFormat::GeoJson, None),
            "brouter-road-trail-980m.geojson"
        );
        assert_eq!(
            export_filename("...", 1000, 0, OutputFormat::Csv, None),
            "brouter-route-1.0km.csv"
        );
        let long = export_filename(&"a".repeat(300), 1500, 0, OutputFormat::Gpx, Some("pins"));
        assert!(long.len() < 255);
        assert!(long.ends_with("-1.5km-pins.gpx"));
    }

    #[test]
    fn format_iso_time_handles_multi_month_and_leap_years() {
        assert_eq!(format_iso_time(-5), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso_time(31 * 86_400 + 3_661), "1970-02-01T01:01:01Z");
        assert_eq!(format_iso_time(59 * 86_400), "1970-03-01T00:00:00Z");
        assert_eq!(format_iso_time(789 * 86_400), "1972-02-29T00:00:00Z");
        assert_eq!(format_iso_time(11_016 * 86_400), "2000-02-29T00:00:00Z");

        // Verify cache transitions across same-day and multi-day boundaries
        let mut cache = IsoTimeCache::new();
        let mut out = String::new();
        for secs in [0i64, 1, 86_399, 86_400, 86_401, 11_016 * 86_400 + 42] {
            out.clear();
            cache.write_iso_time(&mut out, secs);
            assert_eq!(out, format_iso_time(secs));
        }
    }

    #[test]
    fn write_elev_meters_matches_float_formatting_for_all_i16() {
        let mut buf = String::with_capacity(12);
        for selev in i16::MIN..=i16::MAX {
            buf.clear();
            write_elev_meters(&mut buf, selev);
            assert_eq!(buf, format!("{:.2}", f64::from(selev) / 4.0), "selev={selev}");
        }
    }

    #[test]
    fn write_f32_3dp_matches_std_formatting() {
        let mut buf = String::with_capacity(16);
        let special = [
            0.0f32,
            -0.0,
            -1.2345,
            f32::MIN_POSITIVE,
            0.0004999,
            0.0005,
            0.0015,
            0.0625,
            0.1875,
            0.3125,
            1.0005,
            1_999_999.9,
            2_000_000.0,
            1e9,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ];
        for v in special {
            buf.clear();
            write_f32_3dp(&mut buf, v);
            assert_eq!(buf, format!("{v:.3}"), "val={v:?}");
        }
        // Check all exact 1/16ths (the exact half-millisecond ties) from 0 to 10_000
        for k in 0..=160_000u32 {
            let v = (k as f32) / 16.0;
            buf.clear();
            write_f32_3dp(&mut buf, v);
            assert_eq!(buf, format!("{v:.3}"), "k={k} v={v:?}");
        }
        // Check dense ULP neighborhoods around tricky decimal boundaries
        for base in [0.0005f32, 0.0625, 1.0005, 99.9995, 12345.678] {
            let bits = base.to_bits();
            for delta in -64i32..=64 {
                let v = f32::from_bits(bits.wrapping_add_signed(delta));
                buf.clear();
                write_f32_3dp(&mut buf, v);
                assert_eq!(buf, format!("{v:.3}"), "base={base} delta={delta} v={v:?}");
            }
        }
    }

    #[test]
    fn csv_and_geojson_sanitize_tsv_control_chars() {
        let mut track = OsmTrack::new("t");
        let msg = MessageData {
            lon: RawCoord::LON_OFFSET + 8_000_000,
            lat: RawCoord::LAT_OFFSET + 50_000_000,
            way_key_values: Some("highway=track\tname=a\nb\rc".into()),
            node_key_values: Some("note=x\ty\nz".into()),
            ..Default::default()
        };
        track.nodes.push(PathElement::new(
            RawCoord::new(msg.lon, msg.lat),
            400,
            0,
            Some(msg),
        ));

        let csv = format_csv(&track);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 2, "embedded newlines must not split CSV rows: {csv:?}");
        assert_eq!(lines[1].split('\t').count(), MESSAGES_HEADER.split('\t').count());

        let json = format_geojson(&track);
        assert!(json.contains("highway=track name=a b c"));
        assert!(json.contains("note=x y z"));
    }
}

//! Track formatters (GPX 1.1, GeoJSON, KML, CSV) matching BRouter's exact output schemas.

use std::fmt::Write;

use brouter_mapaccess::WaypointType;
use brouter_util::{RawCoord, escape_json, escape_xml10};

use crate::config::{OutputFormat, TurnInstructionMode};
use crate::track::{BROUTER_VERSION, MESSAGES_HEADER, OsmTrack};

pub fn format_track(track: &OsmTrack, format: OutputFormat) -> String {
    match format {
        OutputFormat::Gpx => format_gpx(track),
        OutputFormat::GeoJson => format_geojson(track),
        OutputFormat::Kml => format_kml(track),
        OutputFormat::Csv => format_csv(track),
    }
}

fn format_time_hms(total_secs: i32) -> String {
    let secs = total_secs.max(0);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn format_energy_kwh(joules: i32) -> String {
    let kwh = f64::from(joules) / 3_600_000.0;
    let rounded = (kwh * 100.0).round() / 100.0;
    if rounded == 0.0 {
        ".0kwh".into()
    } else {
        format!("{rounded:.2}kwh")
    }
}

/// Formats an `OsmTrack` as GPX 1.1 matching `btools.router.FormatGpx`.
pub fn format_gpx(track: &OsmTrack) -> String {
    let mut s = String::with_capacity(track.nodes.len() * 64 + 1024);
    let _ = writeln!(s, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    let _ = writeln!(
        s,
        "<!-- track-length = {} filtered ascend = {} plain-ascend = {} cost={} energy={} time={} -->",
        track.distance,
        track.ascend,
        track.plain_ascend,
        track.cost,
        format_energy_kwh(track.energy),
        format_time_hms(track.total_seconds())
    );
    let _ = writeln!(s, "<gpx ");
    let _ = writeln!(s, " xmlns=\"http://www.topografix.com/GPX/1/1\" ");
    let _ = writeln!(s, " xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" ");
    let _ = writeln!(
        s,
        " xsi:schemaLocation=\"http://www.topografix.com/GPX/1/1 http://www.topografix.com/GPX/1/1/gpx.xsd\" "
    );
    let _ = writeln!(s, " creator=\"BRouter-{BROUTER_VERSION}\" version=\"1.1\">");

    // POIs
    for poi in &track.pois {
        let _ = writeln!(
            s,
            " <wpt lon=\"{}\" lat=\"{}\">",
            poi.coord.format_lon(),
            poi.coord.format_lat()
        );
        let _ = writeln!(s, "  <name>{}</name>", escape_xml10(&poi.name));
        let _ = writeln!(s, "  <type>poi</type>");
        let _ = writeln!(s, " </wpt>");
    }

    // Optional exported waypoints
    if track.export_waypoints {
        for wp in &track.matched_waypoints {
            let _ = writeln!(
                s,
                " <wpt lon=\"{}\" lat=\"{}\">",
                wp.waypoint.format_lon(),
                wp.waypoint.format_lat()
            );
            let _ = writeln!(s, "  <name>{}</name>", escape_xml10(&wp.name));
            let wtype = match wp.wpt_type {
                WaypointType::Direct => "beeline",
                WaypointType::Meeting => "via",
                _ => "shaping",
            };
            let _ = writeln!(s, "  <type>{wtype}</type>");
            let _ = writeln!(s, " </wpt>");
        }
    }
    if track.export_corrected_waypoints {
        for wp in &track.matched_waypoints {
            if let Some(cp) = wp.corrected_point.or(wp.crosspoint) {
                let _ = writeln!(
                    s,
                    " <wpt lon=\"{}\" lat=\"{}\">",
                    cp.format_lon(),
                    cp.format_lat()
                );
                let _ = writeln!(s, "  <name>{}</name>", escape_xml10(&wp.name));
                let _ = writeln!(s, "  <type>corrected</type>");
                let _ = writeln!(s, " </wpt>");
            }
        }
    }

    // Turn instructions (mode-aware GPX formatting matching FormatGpx)
    let ti_mode = track
        .voice_hints
        .as_ref()
        .map_or(TurnInstructionMode::None, |v| v.turn_instruction_mode);
    if let Some(vhl) = &track.voice_hints
        && !vhl.list.is_empty()
            && matches!(
                ti_mode,
                TurnInstructionMode::AutoChoose
                    | TurnInstructionMode::LocusStyle
                    | TurnInstructionMode::OsmAndStyle
                    | TurnInstructionMode::GpsiesStyle
                    | TurnInstructionMode::OruxStyle
            )
        {
            for hint in &vhl.list {
                let _ = writeln!(
                    s,
                    " <wpt lon=\"{}\" lat=\"{}\">",
                    hint.coord.format_lon(),
                    hint.coord.format_lat()
                );
                match ti_mode {
                    TurnInstructionMode::OsmAndStyle => {
                        let _ = writeln!(
                            s,
                            "  <name>{}</name>",
                            escape_xml10(&hint.cmd.human_label(hint.roundabout_exit))
                        );
                        let _ = writeln!(s, "  <desc>{}</desc>", hint.cmd.osmand_command());
                        let _ = writeln!(s, "  <type>{}</type>", hint.cmd.osmand_command());
                    }
                    TurnInstructionMode::LocusStyle => {
                        let _ = writeln!(
                            s,
                            "  <name>{}</name>",
                            escape_xml10(&hint.cmd.human_label(hint.roundabout_exit))
                        );
                        let _ = writeln!(s, "  <sym>{}</sym>", hint.cmd.locus_action(hint.roundabout_exit));
                    }
                    TurnInstructionMode::OruxStyle => {
                        let _ = writeln!(
                            s,
                            "  <name>{}</name>",
                            escape_xml10(&hint.cmd.human_label(hint.roundabout_exit))
                        );
                        let _ = writeln!(s, "  <sym>{}</sym>", hint.cmd.orux_action(hint.roundabout_exit));
                    }
                    _ => {
                        let _ = writeln!(
                            s,
                            "  <name>{}</name>",
                            escape_xml10(&hint.cmd.human_label(hint.roundabout_exit))
                        );
                        let _ = writeln!(s, "  <sym>{}</sym>", hint.cmd.symbol());
                    }
                }
                let _ = writeln!(s, " </wpt>");
            }
        }

    let _ = writeln!(s, " <trk>");
    let _ = writeln!(s, "  <name>{}</name>", escape_xml10(&track.name));
    let _ = writeln!(s, "  <trkseg>");
    for node in &track.nodes {
        let ele_tag = if node.selev == i16::MIN {
            String::new()
        } else {
            format!("<ele>{:.2}</ele>", node.elev_meters())
        };
        let time_tag = if track.show_time {
            format!("<time>{}</time>", format_iso_time(node.time() as i64))
        } else {
            String::new()
        };
        let _ = writeln!(
            s,
            "   <trkpt lon=\"{}\" lat=\"{}\">{ele_tag}{time_tag}</trkpt>",
            node.coord.format_lon(),
            node.coord.format_lat(),
        );
    }
    let _ = writeln!(s, "  </trkseg>");
    let _ = writeln!(s, " </trk>");
    let _ = writeln!(s, "</gpx>");
    s
}

fn format_iso_time(offset_secs: i64) -> String {
    let secs = offset_secs.max(0);
    let h = (secs / 3600) % 24;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let d = 1 + (secs / 86400);
    format!("1970-01-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Formats an `OsmTrack` as GeoJSON matching `btools.router.FormatJson` (compatible with brouter-web & bikerouter).
pub fn format_geojson(track: &OsmTrack) -> String {
    let ti_mode = track
        .voice_hints
        .as_ref()
        .map_or(TurnInstructionMode::None, |v| v.turn_instruction_mode);

    let mut s = String::with_capacity(track.nodes.len() * 48 + 2048);
    s.push_str("{\n");
    s.push_str("  \"type\": \"FeatureCollection\",\n");
    s.push_str("  \"features\": [\n");
    s.push_str("    {\n");
    s.push_str("      \"type\": \"Feature\",\n");
    s.push_str("      \"properties\": {\n");
    let _ = writeln!(s, "        \"creator\": \"BRouter-{BROUTER_VERSION}\",");
    let _ = writeln!(s, "        \"name\": \"{}\",", escape_json(&track.name));
    let _ = writeln!(s, "        \"track-length\": \"{}\",", track.distance);
    let _ = writeln!(s, "        \"filtered ascend\": \"{}\",", track.ascend);
    let _ = writeln!(s, "        \"plain-ascend\": \"{}\",", track.plain_ascend);
    let _ = writeln!(s, "        \"total-time\": \"{}\",", track.total_seconds());
    let _ = writeln!(s, "        \"total-energy\": \"{}\",", track.energy);
    let _ = writeln!(s, "        \"cost\": \"{}\",", track.cost);

    if let Some(vhl) = &track.voice_hints
        && !vhl.list.is_empty() {
            s.push_str("        \"voicehints\": [\n");
            for (i, hint) in vhl.list.iter().enumerate() {
                let _ = write!(
                    s,
                    "          [{},{},{},{:.1},{}",
                    hint.index_in_track,
                    hint.cmd.json_index(),
                    hint.roundabout_exit,
                    hint.distance_to_next,
                    hint.angle as i32
                );
                if matches!(
                    ti_mode,
                    TurnInstructionMode::CommentStyle | TurnInstructionMode::CommentStyle2
                ) {
                    let _ = write!(s, ",\"{}\"", escape_json(&hint.format_geometry()));
                }
                if i + 1 < vhl.list.len() {
                    s.push_str("],\n");
                } else {
                    s.push_str("]\n");
                }
            }
            s.push_str("        ],\n");
        }

    // Aggregated messages table
    let msgs = track.aggregate_messages();
    s.push_str("        \"messages\": [\n");
    let header_cols: Vec<String> = MESSAGES_HEADER
        .split('\t')
        .map(|c| format!("\"{c}\""))
        .collect();
    if msgs.is_empty() {
        let _ = writeln!(s, "          [{}]", header_cols.join(", "));
    } else {
        let _ = writeln!(s, "          [{}],", header_cols.join(", "));
        for (i, row) in msgs.iter().enumerate() {
            let cols: Vec<String> = row
                .split('\t')
                .map(|c| format!("\"{}\"", escape_json(c)))
                .collect();
            let comma = if i + 1 < msgs.len() { "," } else { "" };
            let _ = writeln!(s, "          [{}]{comma}", cols.join(", "));
        }
    }

    let has_times = track.total_seconds() > 0;
    let speed_profile = if track.show_speed_profile {
        track.aggregate_speed_profile()
    } else {
        Vec::new()
    };
    let has_speed_profile = !speed_profile.is_empty();

    if has_times || has_speed_profile {
        s.push_str("        ],\n");
        if has_times {
            s.push_str("        \"times\": [");
            for (i, n) in track.nodes.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let _ = write!(s, "{:.3}", n.time());
            }
            if has_speed_profile {
                s.push_str("],\n");
            } else {
                s.push_str("]\n");
            }
        }
        if has_speed_profile {
            s.push_str("        \"speedprofile\": [\n");
            for (i, row) in speed_profile.iter().enumerate() {
                let comma = if i + 1 < speed_profile.len() { "," } else { "" };
                let _ = writeln!(
                    s,
                    "          [{}, {}, {}, {}, {}, {}]{comma}",
                    row[0], row[1], row[2], row[3], row[4], row[5]
                );
            }
            s.push_str("        ]\n");
        }
    } else {
        s.push_str("        ]\n");
    }

    s.push_str("      },\n");
    s.push_str("      \"geometry\": {\n");
    s.push_str("        \"type\": \"LineString\",\n");
    s.push_str("        \"coordinates\": [\n");
    for (i, n) in track.nodes.iter().enumerate() {
        let comma = if i + 1 < track.nodes.len() { "," } else { "" };
        if n.selev == i16::MIN {
            let _ = writeln!(
                s,
                "          [{}, {}]{comma}",
                n.coord.format_lon(),
                n.coord.format_lat()
            );
        } else {
            let _ = writeln!(
                s,
                "          [{}, {}, {:.2}]{comma}",
                n.coord.format_lon(),
                n.coord.format_lat(),
                n.elev_meters()
            );
        }
    }
    s.push_str("        ]\n");
    s.push_str("      }\n");

    let mut extra_features: Vec<String> = Vec::new();
    for poi in &track.pois {
        extra_features.push(point_feature("poi", &poi.name, poi.coord, poi.selev));
    }
    if track.export_waypoints {
        for wp in &track.matched_waypoints {
            let wtype = match wp.wpt_type {
                WaypointType::Direct => "beeline",
                WaypointType::Meeting => "via",
                _ => "shaping",
            };
            extra_features.push(point_feature(wtype, &wp.name, wp.waypoint, i16::MIN));
        }
    }
    if track.export_corrected_waypoints {
        for wp in &track.matched_waypoints {
            if let Some(cp) = wp.corrected_point.or(wp.crosspoint) {
                extra_features.push(point_feature("corrected", &wp.name, cp, i16::MIN));
            }
        }
    }

    if extra_features.is_empty() {
        s.push_str("    }\n");
    } else {
        s.push_str("    },\n");
        for (i, f) in extra_features.iter().enumerate() {
            s.push_str(f);
            if i + 1 < extra_features.len() {
                s.push_str(",\n");
            } else {
                s.push('\n');
            }
        }
    }

    s.push_str("  ]\n");
    s.push_str("}\n");
    s
}

fn point_feature(kind: &str, name: &str, coord: RawCoord, selev: i16) -> String {
    let ele_part = if selev == i16::MIN {
        String::new()
    } else {
        format!(", {:.2}", f64::from(selev) / 4.0)
    };
    format!(
        "    {{\n      \"type\": \"Feature\",\n      \"properties\": {{\n        \"name\": \"{}\",\n        \"type\": \"{kind}\"\n      }},\n      \"geometry\": {{\n        \"type\": \"Point\",\n        \"coordinates\": [{}, {}{ele_part}]\n      }}\n    }}",
        escape_json(name),
        coord.format_lon(),
        coord.format_lat()
    )
}

/// Formats an `OsmTrack` as KML 2.2 matching `btools.router.FormatKml`.
pub fn format_kml(track: &OsmTrack) -> String {
    let mut s = String::with_capacity(track.nodes.len() * 32 + 512);
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<kml xmlns=\"http://www.opengis.net/kml/2.2\">\n");
    s.push_str("  <Document>\n");
    let _ = writeln!(s, "    <name>{}</name>", escape_xml10(&track.name));
    s.push_str("    <Placemark>\n");
    let _ = writeln!(s, "      <name>{}</name>", escape_xml10(&track.name));
    s.push_str("      <LineString>\n");
    s.push_str("        <tessellate>1</tessellate>\n");
    s.push_str("        <coordinates>\n");
    for n in &track.nodes {
        if n.selev == i16::MIN {
            let _ = writeln!(s, "          {},{}", n.coord.format_lon(), n.coord.format_lat());
        } else {
            let _ = writeln!(
                s,
                "          {},{},{:.2}",
                n.coord.format_lon(),
                n.coord.format_lat(),
                n.elev_meters()
            );
        }
    }
        s.push_str("        </coordinates>\n");
    s.push_str("      </LineString>\n");
    s.push_str("    </Placemark>\n");

    if !track.pois.is_empty() {
        s.push_str("    <Folder>\n");
        s.push_str("      <name>POIs</name>\n");
        for poi in &track.pois {
            s.push_str("      <Placemark>\n");
            let _ = writeln!(s, "        <name>{}</name>", escape_xml10(&poi.name));
            s.push_str("        <Point><coordinates>");
            if poi.selev == i16::MIN {
                let _ = write!(s, "{},{}", poi.coord.format_lon(), poi.coord.format_lat());
            } else {
                let _ = write!(
                    s,
                    "{},{},{:.2}",
                    poi.coord.format_lon(),
                    poi.coord.format_lat(),
                    f64::from(poi.selev) / 4.0
                );
            }
            s.push_str("</coordinates></Point>\n");
            s.push_str("      </Placemark>\n");
        }
        s.push_str("    </Folder>\n");
    }

    if track.export_waypoints && !track.matched_waypoints.is_empty() {
        s.push_str("    <Folder>\n");
        s.push_str("      <name>Waypoints</name>\n");
        for wp in &track.matched_waypoints {
            s.push_str("      <Placemark>\n");
            let _ = writeln!(s, "        <name>{}</name>", escape_xml10(&wp.name));
            let _ = writeln!(
                s,
                "        <Point><coordinates>{},{}</coordinates></Point>",
                wp.waypoint.format_lon(),
                wp.waypoint.format_lat()
            );
            s.push_str("      </Placemark>\n");
        }
        s.push_str("    </Folder>\n");
    }
    if track.export_corrected_waypoints && !track.matched_waypoints.is_empty() {
        s.push_str("    <Folder>\n");
        s.push_str("      <name>CorrectedWaypoints</name>\n");
        for wp in &track.matched_waypoints {
            if let Some(cp) = wp.corrected_point.or(wp.crosspoint) {
                s.push_str("      <Placemark>\n");
                let _ = writeln!(s, "        <name>{}</name>", escape_xml10(&wp.name));
                let _ = writeln!(
                    s,
                    "        <Point><coordinates>{},{}</coordinates></Point>",
                    cp.format_lon(),
                    cp.format_lat()
                );
                s.push_str("      </Placemark>\n");
            }
        }
        s.push_str("    </Folder>\n");
    }

    s.push_str("  </Document>\n");
    s.push_str("</kml>\n");
    s
}

/// Formats an `OsmTrack` as TSV/CSV message table matching `btools.router.FormatCsv`.
pub fn format_csv(track: &OsmTrack) -> String {
    let mut s = String::with_capacity(1024);
    s.push_str(MESSAGES_HEADER);
    s.push('\n');
    for row in track.aggregate_messages() {
        s.push_str(&row);
        s.push('\n');
    }
    s
}

pub fn format_waypoint_gpx(name: &str, coord: RawCoord, selev: i16, desc: Option<&str>) -> String {
    format_waypoints_gpx(&[(name, coord, selev, desc)])
}

/// Formats one or more snapped info/elevation waypoints as GPX 1.1 `<wpt>` elements.
pub fn format_waypoints_gpx(items: &[(&str, RawCoord, i16, Option<&str>)]) -> String {
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str(&format!(
        "<gpx xmlns=\"http://www.topografix.com/GPX/1/1\" creator=\"BRouter-{BROUTER_VERSION}\" version=\"1.1\">\n"
    ));
    for &(name, coord, selev, desc) in items {
        let _ = writeln!(
            s,
            " <wpt lon=\"{}\" lat=\"{}\">",
            coord.format_lon(),
            coord.format_lat()
        );
        if selev != i16::MIN {
            let _ = writeln!(s, "  <ele>{:.2}</ele>", f64::from(selev) / 4.0);
        }
        let _ = writeln!(s, "  <name>{}</name>", escape_xml10(name));
        if let Some(d) = desc {
            let _ = writeln!(s, "  <desc>{}</desc>", escape_xml10(d));
        }
        s.push_str(" </wpt>\n");
    }
    s.push_str("</gpx>\n");
    s
}

pub fn format_waypoint_geojson(
    name: &str,
    coord: RawCoord,
    selev: i16,
    desc: Option<&str>,
) -> String {
    format_waypoints_geojson(&[(name, coord, selev, desc)])
}

/// Formats one or more snapped info/elevation waypoints as a GeoJSON `FeatureCollection`.
pub fn format_waypoints_geojson(items: &[(&str, RawCoord, i16, Option<&str>)]) -> String {
    let mut s = String::from("{\n  \"type\": \"FeatureCollection\",\n  \"features\": [\n");
    for (idx, &(name, coord, selev, desc)) in items.iter().enumerate() {
        let coords = if selev == i16::MIN {
            format!("[{}, {}]", coord.format_lon(), coord.format_lat())
        } else {
            let elev = f64::from(selev) / 4.0;
            format!("[{}, {}, {elev:.2}]", coord.format_lon(), coord.format_lat())
        };
        let msg_line = match desc {
            Some(d) => format!(",\n        \"message\": \"{}\"", escape_json(d)),
            None => String::new(),
        };
        let comma = if idx + 1 < items.len() { "," } else { "" };
        let _ = write!(
            s,
            "    {{\n      \"type\": \"Feature\",\n      \"properties\": {{\n        \"creator\": \"BRouter-{BROUTER_VERSION}\",\n        \"name\": \"{}\",\n        \"type\": \"info\"{msg_line}\n      }},\n      \"geometry\": {{\n        \"type\": \"Point\",\n        \"coordinates\": {coords}\n      }}\n    }}{comma}\n",
            escape_json(name),
        );
    }
    s.push_str("  ]\n}\n");
    s
}

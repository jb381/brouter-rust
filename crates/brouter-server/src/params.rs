//! HTTP & CLI parameter parsing matching `RoutingParamCollector` and `ServerHandler`.

use std::collections::HashMap;

use brouter_core::{
    EngineMode, NogoArea, OutputFormat, Poi, RoutingRequest, TurnInstructionMode, WaypointInput,
};
use brouter_util::RawCoord;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParamError {
    #[error("missing required parameter: {0}")]
    Missing(&'static str),

    #[error("invalid parameter `{name}`: {message}")]
    Invalid { name: &'static str, message: String },
}

/// Parsed HTTP routing query matching all upstream `/brouter` parameters.
#[derive(Debug, Clone)]
pub struct ParsedRouteParams {
    pub profile: String,
    pub profile_overrides: HashMap<String, String>,
    pub request: RoutingRequest,
    pub explicit_format: Option<OutputFormat>,
}

/// Parses URL query or `application/x-www-form-urlencoded` body into a `HashMap<String, String>`.
pub fn parse_form_urlencoded(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode(k);
        let val = percent_decode(v);
        map.insert(key, val);
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes `trackname` matching `ServerHandler.getTrackName`.
pub fn sanitize_track_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        .collect()
}

fn check_lon_lat(name: &'static str, lon: f64, lat: f64) -> Result<(), ParamError> {
    if !lon.is_finite()
        || !lat.is_finite()
        || !(-180.0..=180.0).contains(&lon)
        || !(-90.0..=90.0).contains(&lat)
    {
        return Err(ParamError::Invalid {
            name,
            message: format!("coordinate out of range: ({lon}, {lat})"),
        });
    }
    Ok(())
}

/// Parses `lonlats` string (`lon,lat[,d|m]|lon,lat|...` or `;`-separated, allowing mixed separators).
pub fn parse_lonlats(raw: &str) -> Result<Vec<WaypointInput>, ParamError> {
    let mut waypoints = Vec::new();
    for (idx, part) in raw.split(['|', ';']).filter(|s| !s.trim().is_empty()).enumerate() {
        let mut fields = part.split(',').map(str::trim);
        let lon: f64 = fields
            .next()
            .ok_or_else(|| ParamError::Invalid {
                name: "lonlats",
                message: format!("missing lon at waypoint {idx}"),
            })?
            .parse()
            .map_err(|_| ParamError::Invalid {
                name: "lonlats",
                message: format!("invalid lon in `{part}`"),
            })?;
        let lat: f64 = fields
            .next()
            .ok_or_else(|| ParamError::Invalid {
                name: "lonlats",
                message: format!("missing lat at waypoint {idx}"),
            })?
            .parse()
            .map_err(|_| ParamError::Invalid {
                name: "lonlats",
                message: format!("invalid lat in `{part}`"),
            })?;
        check_lon_lat("lonlats", lon, lat)?;

        let name = if idx == 0 {
            "from".to_owned()
        } else {
            format!("via{idx}")
        };
        let mut wp = WaypointInput::from_lon_lat(name, lon, lat);
        if let Some(flag) = fields.next() {
            match flag {
                "d" => wp.is_direct = true,
                "m" => wp.is_meeting = true,
                _ => {}
            }
        }
        waypoints.push(wp);
    }

    if waypoints.len() >= 2
        && let Some(last) = waypoints.last_mut() {
            last.name = "to".to_owned();
        }
    Ok(waypoints)
}

/// Parses `nogos` (`lon,lat,radius[,weight]|...`).
pub fn parse_nogos(raw: &str) -> Result<Vec<NogoArea>, ParamError> {
    let mut nogos = Vec::new();
    for (idx, part) in raw.split('|').filter(|s| !s.trim().is_empty()).enumerate() {
        let fields: Vec<&str> = part.split(',').map(str::trim).collect();
        if fields.len() < 3 {
            return Err(ParamError::Invalid {
                name: "nogos",
                message: format!("expected lon,lat,radius[,weight], got `{part}`"),
            });
        }
        let lon: f64 = fields[0].parse().map_err(|_| ParamError::Invalid {
            name: "nogos",
            message: format!("invalid lon in `{part}`"),
        })?;
        let lat: f64 = fields[1].parse().map_err(|_| ParamError::Invalid {
            name: "nogos",
            message: format!("invalid lat in `{part}`"),
        })?;
        let radius: f64 = fields[2].parse().map_err(|_| ParamError::Invalid {
            name: "nogos",
            message: format!("invalid radius in `{part}`"),
        })?;
        check_lon_lat("nogos", lon, lat)?;
        if !radius.is_finite() || radius < 0.0 {
            return Err(ParamError::Invalid {
                name: "nogos",
                message: format!("invalid radius in `{part}`"),
            });
        }
        let weight = if fields.len() >= 4 && !fields[3].is_empty() {
            let w: f64 = fields[3].parse().map_err(|_| ParamError::Invalid {
                name: "nogos",
                message: format!("invalid weight in `{part}`"),
            })?;
            if w < 0.0 || w.is_nan() {
                None
            } else {
                Some(w)
            }
        } else {
            None
        };
        nogos.push(NogoArea::circle(
            format!("nogo{idx}"),
            RawCoord::from_lon_lat(lon, lat),
            radius,
            weight,
        ));
    }
    Ok(nogos)
}

/// Parses `polylines` or `polygons` (`lon,lat,lon,lat,...[,weight]|...`).
pub fn parse_nogo_shapes(raw: &str, closed: bool) -> Result<Vec<NogoArea>, ParamError> {
    let name_key = if closed { "polygons" } else { "polylines" };
    let mut nogos = Vec::new();
    for (idx, part) in raw.split('|').filter(|s| !s.trim().is_empty()).enumerate() {
        let nums: Vec<f64> = part
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<f64>().map_err(|_| ParamError::Invalid {
                    name: name_key,
                    message: format!("invalid number `{s}`"),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let has_weight = nums.len() % 2 == 1;
        let coord_nums = if has_weight {
            &nums[..nums.len() - 1]
        } else {
            &nums[..]
        };
        let weight = if has_weight {
            let w = *nums.last().unwrap();
            if w < 0.0 || w.is_nan() { None } else { Some(w) }
        } else {
            None
        };

        let min_points = if closed { 3 } else { 2 };
        if coord_nums.len() / 2 < min_points {
            return Err(ParamError::Invalid {
                name: name_key,
                message: format!("need at least {min_points} coordinate pairs"),
            });
        }
        let mut points = Vec::with_capacity(coord_nums.len() / 2);
        for pair in coord_nums.as_chunks::<2>().0 {
            check_lon_lat(name_key, pair[0], pair[1])?;
            points.push(RawCoord::from_lon_lat(pair[0], pair[1]));
        }
        nogos.push(NogoArea::polygon(
            format!("{name_key}{idx}"),
            points,
            closed,
            weight,
        ));
    }
    Ok(nogos)
}

/// Parses `pois` (`lon,lat,name|...`).
pub fn parse_pois(raw: &str) -> Result<Vec<Poi>, ParamError> {
    let mut pois = Vec::new();
    for part in raw.split('|').filter(|s| !s.trim().is_empty()) {
        let mut fields = part.splitn(3, ',');
        let lon: f64 = fields
            .next()
            .unwrap_or("")
            .trim()
            .parse()
            .map_err(|_| ParamError::Invalid {
                name: "pois",
                message: format!("invalid lon in `{part}`"),
            })?;
        let lat: f64 = fields
            .next()
            .unwrap_or("")
            .trim()
            .parse()
            .map_err(|_| ParamError::Invalid {
                name: "pois",
                message: format!("invalid lat in `{part}`"),
            })?;
        check_lon_lat("pois", lon, lat)?;
        let name = fields.next().unwrap_or("poi").trim().to_owned();
        pois.push(Poi {
            name,
            coord: RawCoord::from_lon_lat(lon, lat),
            selev: i16::MIN,
        });
    }
    Ok(pois)
}

/// Converts a raw `/brouter` parameter map into a validated [`ParsedRouteParams`].
pub fn parse_route_params(params: &HashMap<String, String>) -> Result<ParsedRouteParams, ParamError> {
    let lonlats = params
        .get("lonlats")
        .filter(|s| !s.trim().is_empty())
        .ok_or(ParamError::Missing("lonlats"))?;
    let profile = params
        .get("profile")
        .filter(|s| !s.trim().is_empty())
        .ok_or(ParamError::Missing("profile"))?
        .clone();

    let mut waypoints = parse_lonlats(lonlats)?;

    // Apply `straight=idx1,idx2,...` direct routing indices
    if let Some(straight) = params.get("straight").filter(|s| !s.trim().is_empty()) {
        for tok in straight.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let idx: usize = tok.parse().map_err(|_| ParamError::Invalid {
                name: "straight",
                message: format!("invalid index `{tok}`"),
            })?;
            if let Some(wp) = waypoints.get_mut(idx) {
                wp.is_direct = true;
            }
        }
    }

    let mut request = RoutingRequest::new(waypoints);

    if let Some(n) = params.get("nogos").filter(|s| !s.trim().is_empty()) {
        request.nogos.extend(parse_nogos(n)?);
    }
    if let Some(p) = params.get("polylines").filter(|s| !s.trim().is_empty()) {
        request.nogos.extend(parse_nogo_shapes(p, false)?);
    }
    if let Some(p) = params.get("polygons").filter(|s| !s.trim().is_empty()) {
        request.nogos.extend(parse_nogo_shapes(p, true)?);
    }
    if let Some(p) = params.get("pois").filter(|s| !s.trim().is_empty()) {
        request.pois = parse_pois(p)?;
    }

    if let Some(alt) = params.get("alternativeidx").filter(|s| !s.trim().is_empty()) {
        let idx: i32 = alt.trim().parse().map_err(|_| ParamError::Invalid {
            name: "alternativeidx",
            message: format!("invalid integer `{alt}`"),
        })?;
        request.alternative_idx = idx.clamp(0, 3) as u8;
    }

    let explicit_format = if let Some(fmt) = params.get("format").filter(|s| !s.trim().is_empty()) {
        let f = OutputFormat::parse(fmt);
        request.format = f;
        Some(f)
    } else {
        None
    };

    if let Some(tn) = params.get("trackname").filter(|s| !s.trim().is_empty()) {
        let clean = sanitize_track_name(tn);
        if !clean.is_empty() {
            request.track_name = Some(clean);
        }
    }

    if let Some(v) = params.get("exportWaypoints").filter(|s| !s.trim().is_empty()) {
        request.export_waypoints = v.trim().parse::<i32>().unwrap_or(0) != 0;
    }
    if let Some(v) = params
        .get("exportCorrectedWaypoints")
        .filter(|s| !s.trim().is_empty())
    {
        request.export_corrected_waypoints = v.trim().parse::<i32>().unwrap_or(0) != 0;
    }

    if let Some(ti) = params.get("timode").filter(|s| !s.trim().is_empty()) {
        let code: i32 = ti.trim().parse().map_err(|_| ParamError::Invalid {
            name: "timode",
            message: format!("invalid integer `{ti}`"),
        })?;
        request.turn_instruction_mode = Some(TurnInstructionMode::from_code(code));
    }

    if let Some(h) = params.get("heading").filter(|s| !s.trim().is_empty()) {
        let deg: f32 = h.trim().parse().map_err(|_| ParamError::Invalid {
            name: "heading",
            message: format!("invalid float `{h}`"),
        })?;
        if !deg.is_finite() {
            return Err(ParamError::Invalid {
                name: "heading",
                message: format!("non-finite heading `{h}`"),
            });
        }
        request.heading = Some(deg.round() as i32);
    }

    if let Some(em) = params.get("engineMode").filter(|s| !s.trim().is_empty()) {
        let code: i32 = em.trim().parse().map_err(|_| ParamError::Invalid {
            name: "engineMode",
            message: format!("invalid integer `{em}`"),
        })?;
        request.engine_mode = EngineMode::from_code(code);
    }

    if let Some(rd) = params
        .get("roundtripDistance")
        .filter(|s| !s.trim().is_empty())
    {
        let dist_m: f64 = rd.trim().parse().map_err(|_| ParamError::Invalid {
            name: "roundtripDistance",
            message: format!("invalid float `{rd}`"),
        })?;
        if !dist_m.is_finite() || dist_m <= 0.0 || dist_m > 100_000.0 {
            return Err(ParamError::Invalid {
                name: "roundtripDistance",
                message: format!("must be finite and in (0, 100000] meters, got `{rd}`"),
            });
        }
        request.roundtrip_distance_m = Some(dist_m);
    }

    if let Some(rdir) = params
        .get("roundtripDirection")
        .filter(|s| !s.trim().is_empty())
    {
        let deg: f64 = rdir.trim().parse().map_err(|_| ParamError::Invalid {
            name: "roundtripDirection",
            message: format!("invalid float `{rdir}`"),
        })?;
        if !deg.is_finite() || !(-360.0..=360.0).contains(&deg) {
            return Err(ParamError::Invalid {
                name: "roundtripDirection",
                message: format!("must be finite and in [-360, 360], got `{rdir}`"),
            });
        }
        request.roundtrip_direction_deg = Some(deg);
    }

    if let Some(rpts) = params
        .get("roundtripPoints")
        .filter(|s| !s.trim().is_empty())
    {
        let pts: usize = rpts.trim().parse().map_err(|_| ParamError::Invalid {
            name: "roundtripPoints",
            message: format!("invalid integer `{rpts}`"),
        })?;
        if !(3..=12).contains(&pts) {
            return Err(ParamError::Invalid {
                name: "roundtripPoints",
                message: format!("must be between 3 and 12, got `{rpts}`"),
            });
        }
        request.roundtrip_points = Some(pts);
    }

    if let Some(same) = params
        .get("allowSameway")
        .filter(|s| !s.trim().is_empty())
    {
        request.allow_same_way_back = same.trim().parse::<i32>().unwrap_or(0) != 0;
    }

    // Collect `profile:<key>=<val>` dynamic overrides
    let mut profile_overrides = HashMap::new();
    for (k, v) in params {
        if let Some(key) = k.strip_prefix("profile:")
            && !key.is_empty() {
                profile_overrides.insert(key.to_owned(), v.clone());
            }
    }

    Ok(ParsedRouteParams {
        profile,
        profile_overrides,
        request,
        explicit_format,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params_from(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn parses_standard_route_params_and_overrides() {
        let map = params_from(&[
            ("lonlats", "8.6821,50.1109|8.2473,50.0782"),
            ("profile", "trekking"),
            ("alternativeidx", "2"),
            ("format", "geojson"),
            ("timode", "3"),
            ("nogos", "8.5,50.1,150"),
            ("profile:avoid_unsafe", "1"),
            ("trackname", "My Route! ../2026"),
        ]);
        let parsed = parse_route_params(&map).expect("valid route params");
        assert_eq!(parsed.profile, "trekking");
        assert_eq!(parsed.request.waypoints.len(), 2);
        assert_eq!(parsed.request.alternative_idx, 2);
        assert_eq!(parsed.explicit_format, Some(OutputFormat::GeoJson));
        assert_eq!(parsed.request.nogos.len(), 1);
        assert_eq!(
            parsed.profile_overrides.get("avoid_unsafe").map(String::as_str),
            Some("1")
        );
        assert_eq!(parsed.request.track_name.as_deref(), Some("My Route ..2026"));
    }

    #[test]
    fn parses_engine_modes_matching_java_codes() {
        for (code, expected) in [
            ("0", EngineMode::Routing),
            ("2", EngineMode::GetElev),
            ("3", EngineMode::GetInfo),
            ("4", EngineMode::Roundtrip),
        ] {
            let map = params_from(&[
                ("lonlats", "8.6821,50.1109|8.2473,50.0782"),
                ("profile", "trekking"),
                ("engineMode", code),
            ]);
            let parsed = parse_route_params(&map).expect("valid engine mode");
            assert_eq!(parsed.request.engine_mode, expected);
        }
    }

    #[test]
    fn rejects_invalid_coordinates_and_missing_lonlats() {
        let missing = params_from(&[("profile", "trekking")]);
        assert!(parse_route_params(&missing).is_err());

        let oob = params_from(&[
            ("lonlats", "250.0,50.0|8.2,50.0"),
            ("profile", "trekking"),
        ]);
        assert!(parse_route_params(&oob).is_err());

        let bad_heading = params_from(&[
            ("lonlats", "8.6,50.1|8.2,50.0"),
            ("profile", "trekking"),
            ("heading", "NaN"),
        ]);
        assert!(parse_route_params(&bad_heading).is_err());
    }

    #[test]
    fn form_urlencoded_decodes_percent_and_plus() {
        let parsed = parse_form_urlencoded("lonlats=8.6%2C50.1%7C8.2%2C50.0&trackname=My+Track");
        assert_eq!(parsed.get("lonlats").map(String::as_str), Some("8.6,50.1|8.2,50.0"));
        assert_eq!(parsed.get("trackname").map(String::as_str), Some("My Track"));
    }

    #[test]
    fn parses_roundtrip_parameters_from_ui_url() {
        let map = params_from(&[
            ("lonlats", "8.682100,50.110900"),
            ("profile", "trekking"),
            ("engineMode", "4"),
            ("exportWaypoints", "1"),
            ("roundtripDistance", "7500"),
            ("roundtripDirection", "135.5"),
            ("roundtripPoints", "6"),
            ("allowSameway", "1"),
        ]);
        let parsed = parse_route_params(&map).expect("valid roundtrip params");
        assert_eq!(parsed.request.engine_mode, EngineMode::Roundtrip);
        assert!(parsed.request.export_waypoints);
        assert_eq!(parsed.request.roundtrip_distance_m, Some(7500.0));
        assert_eq!(parsed.request.roundtrip_direction_deg, Some(135.5));
        assert_eq!(parsed.request.roundtrip_points, Some(6));
        assert!(parsed.request.allow_same_way_back);

        let bad = params_from(&[
            ("lonlats", "8.6821,50.1109"),
            ("engineMode", "4"),
            ("roundtripPoints", "99"),
        ]);
        assert!(parse_route_params(&bad).is_err());
    }
}

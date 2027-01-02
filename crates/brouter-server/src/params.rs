//! HTTP & CLI parameter parsing matching `RoutingParamCollector` and `ServerHandler`.

use std::collections::HashMap;

use brouter_core::{
    EngineMode, NogoArea, OutputFormat, Poi, RoutingRequest, TurnInstructionMode, WaypointInput,
};
use brouter_util::{RawCoord, is_valid_lon_lat};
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

const MAX_FORM_PARAMS: usize = 256;
const MAX_FORM_KEY_LEN: usize = 256;

/// Parses URL query or `application/x-www-form-urlencoded` body into an existing map.
pub fn parse_form_urlencoded_into(input: &str, map: &mut HashMap<String, String>) {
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
}

/// Parses URL query or `application/x-www-form-urlencoded` body into an existing map,
/// rejecting inputs with more than `MAX_FORM_PARAMS` pairs or decoded keys exceeding
/// `MAX_FORM_KEY_LEN` bytes.
pub fn try_parse_form_urlencoded_into(
    input: &str,
    map: &mut HashMap<String, String>,
) -> Result<(), ParamError> {
    let mut count = 0usize;
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_FORM_PARAMS {
            return Err(ParamError::Invalid {
                name: "body",
                message: format!("too many form parameters (max {MAX_FORM_PARAMS})"),
            });
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if k.len() > MAX_FORM_KEY_LEN * 3 {
            return Err(ParamError::Invalid {
                name: "body",
                message: format!("form parameter key exceeds {MAX_FORM_KEY_LEN} bytes"),
            });
        }
        let key = percent_decode(k);
        if key.len() > MAX_FORM_KEY_LEN {
            return Err(ParamError::Invalid {
                name: "body",
                message: format!("form parameter key exceeds {MAX_FORM_KEY_LEN} bytes"),
            });
        }
        let val = percent_decode(v);
        map.insert(key, val);
    }
    Ok(())
}

/// Parses URL query or `application/x-www-form-urlencoded` body into a `HashMap<String, String>`.
pub fn parse_form_urlencoded(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    parse_form_urlencoded_into(input, &mut map);
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    if !bytes.iter().any(|&b| b == b'%' || b == b'+') {
        return s.to_owned();
    }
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
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const MAX_WAYPOINTS: usize = 512;
const MAX_NOGOS: usize = 256;
const MAX_NOGO_RADIUS_M: f64 = 500_000.0;
const MAX_NOGO_SHAPES: usize = 256;
const MAX_TOTAL_SHAPE_VERTICES: usize = 8192;
const MAX_POIS: usize = 256;
const MAX_PROFILE_OVERRIDES: usize = 64;
const MAX_OVERRIDE_KV_LEN: usize = 128;
const MAX_TRACKNAME_LEN: usize = 128;

/// Sanitizes `trackname` matching `ServerHandler.getTrackName`, capped at `MAX_TRACKNAME_LEN`.
pub fn sanitize_track_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
        .take(MAX_TRACKNAME_LEN)
        .collect()
}

fn get_nonempty<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn parse_opt_param<T: std::str::FromStr>(
    params: &HashMap<String, String>,
    name: &'static str,
    kind: &'static str,
) -> Result<Option<T>, ParamError> {
    let Some(raw) = get_nonempty(params, name) else {
        return Ok(None);
    };
    raw.trim()
        .parse::<T>()
        .map(Some)
        .map_err(|_| ParamError::Invalid {
            name,
            message: format!("invalid {kind} `{raw}`"),
        })
}

fn parse_bool_flag(params: &HashMap<String, String>, key: &str) -> bool {
    get_nonempty(params, key).is_some_and(|v| v.trim().parse::<i32>().unwrap_or(0) != 0)
}

fn check_lon_lat(name: &'static str, lon: f64, lat: f64) -> Result<(), ParamError> {
    if !is_valid_lon_lat(lon, lat) {
        return Err(ParamError::Invalid {
            name,
            message: format!("coordinate out of range: ({lon}, {lat})"),
        });
    }
    Ok(())
}

fn parse_coord_pair(
    name: &'static str,
    lon_str: &str,
    lat_str: &str,
    part: &str,
) -> Result<(f64, f64), ParamError> {
    let lon: f64 = lon_str.trim().parse().map_err(|_| ParamError::Invalid {
        name,
        message: format!("invalid lon in `{part}`"),
    })?;
    let lat: f64 = lat_str.trim().parse().map_err(|_| ParamError::Invalid {
        name,
        message: format!("invalid lat in `{part}`"),
    })?;
    check_lon_lat(name, lon, lat)?;
    Ok((lon, lat))
}

/// Parses `lonlats` string (`lon,lat[,d|m]|lon,lat|...` or `;`-separated, allowing mixed separators).
pub fn parse_lonlats(raw: &str) -> Result<Vec<WaypointInput>, ParamError> {
    let mut waypoints = Vec::new();
    for (idx, part) in raw
        .split(['|', ';'])
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        if waypoints.len() >= MAX_WAYPOINTS {
            return Err(ParamError::Invalid {
                name: "lonlats",
                message: format!("too many waypoints (max {MAX_WAYPOINTS})"),
            });
        }
        let mut fields = part.split(',').map(str::trim);
        let lon_str = fields.next().ok_or_else(|| ParamError::Invalid {
            name: "lonlats",
            message: format!("missing lon at waypoint {idx}"),
        })?;
        let lat_str = fields.next().ok_or_else(|| ParamError::Invalid {
            name: "lonlats",
            message: format!("missing lat at waypoint {idx}"),
        })?;
        let (lon, lat) = parse_coord_pair("lonlats", lon_str, lat_str, part)?;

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
        && let Some(last) = waypoints.last_mut()
    {
        last.name = "to".to_owned();
    }
    Ok(waypoints)
}

/// Parses `nogos` (`lon,lat,radius[,weight]|...`).
pub fn parse_nogos(raw: &str) -> Result<Vec<NogoArea>, ParamError> {
    let mut nogos = Vec::new();
    add_nogos(raw, &mut nogos)?;
    Ok(nogos)
}

/// Adds the circles in `raw` to `nogos`, which may hold [`MAX_NOGOS`] of them altogether.
fn add_nogos(raw: &str, nogos: &mut Vec<NogoArea>) -> Result<(), ParamError> {
    for (idx, part) in raw.split('|').filter(|s| !s.trim().is_empty()).enumerate() {
        if nogos.len() >= MAX_NOGOS {
            return Err(ParamError::Invalid {
                name: "nogos",
                message: format!("too many nogo circles (max {MAX_NOGOS})"),
            });
        }
        let mut fields = part.split(',').map(str::trim);
        let (Some(lon_s), Some(lat_s), Some(radius_s)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(ParamError::Invalid {
                name: "nogos",
                message: format!("expected lon,lat,radius[,weight], got `{part}`"),
            });
        };
        let (lon, lat) = parse_coord_pair("nogos", lon_s, lat_s, part)?;
        let radius: f64 = radius_s.parse().map_err(|_| ParamError::Invalid {
            name: "nogos",
            message: format!("invalid radius in `{part}`"),
        })?;
        if !radius.is_finite() || !(0.0..=MAX_NOGO_RADIUS_M).contains(&radius) {
            return Err(ParamError::Invalid {
                name: "nogos",
                message: format!(
                    "invalid radius in `{part}` (must be in [0, {MAX_NOGO_RADIUS_M}])"
                ),
            });
        }
        let weight = if let Some(weight_s) = fields.next().filter(|s| !s.is_empty()) {
            let w: f64 = weight_s.parse().map_err(|_| ParamError::Invalid {
                name: "nogos",
                message: format!("invalid weight in `{part}`"),
            })?;
            if !w.is_finite() {
                return Err(ParamError::Invalid {
                    name: "nogos",
                    message: format!("non-finite weight in `{part}`"),
                });
            }
            if w < 0.0 { None } else { Some(w) }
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
    Ok(())
}

/// Parses the older spelling of `nogos`: `nogoLons`, `nogoLats` and `nogoRadi` with one value per
/// circle, separated by commas. Unlike upstream, this never drops a circle silently.
fn parse_nogo_lists(params: &HashMap<String, String>) -> Result<Vec<NogoArea>, ParamError> {
    const NAMES: [&str; 3] = ["nogoLons", "nogoLats", "nogoRadi"];
    let lists = NAMES.map(|name| {
        get_nonempty(params, name).map(|raw| raw.trim_end_matches(',').split(',').collect::<Vec<_>>())
    });
    if lists.iter().all(Option::is_none) {
        return Ok(Vec::new());
    }
    for (name, list) in NAMES.into_iter().zip(&lists) {
        if list.is_none() {
            return Err(ParamError::Missing(name));
        }
    }
    let [lons, lats, radii] = lists.map(Option::unwrap_or_default);
    if lons.len() != lats.len() || lons.len() != radii.len() {
        return Err(ParamError::Invalid {
            name: "nogoLats",
            message: format!(
                "nogoLons, nogoLats and nogoRadi need the same number of values, got {}, {} and {}",
                lons.len(),
                lats.len(),
                radii.len()
            ),
        });
    }
    let circles: Vec<String> = lons
        .iter()
        .zip(lats)
        .zip(radii)
        .map(|((lon, lat), radius)| format!("{lon},{lat},{radius}"))
        .collect();
    parse_nogos(&circles.join("|"))
}

/// Upstream's spelling of a parameter, accepted if ours is missing.
fn or_upstream(params: &HashMap<String, String>, ours: &'static str, upstream: &'static str) -> &'static str {
    if get_nonempty(params, ours).is_none() && get_nonempty(params, upstream).is_some() {
        upstream
    } else {
        ours
    }
}

/// Parses `polylines` or `polygons` (`lon,lat,lon,lat,...[,weight]|...`).
pub fn parse_nogo_shapes(raw: &str, closed: bool) -> Result<Vec<NogoArea>, ParamError> {
    let name_key = if closed { "polygons" } else { "polylines" };
    let mut nogos = Vec::new();
    let mut total_vertices = 0usize;
    for (idx, part) in raw.split('|').filter(|s| !s.trim().is_empty()).enumerate() {
        if nogos.len() >= MAX_NOGO_SHAPES {
            return Err(ParamError::Invalid {
                name: name_key,
                message: format!("too many {name_key} (max {MAX_NOGO_SHAPES})"),
            });
        }
        let min_points = if closed { 3 } else { 2 };
        let mut points = Vec::new();
        let mut pending_lon: Option<f64> = None;
        for tok in part.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let val: f64 = tok.parse().map_err(|_| ParamError::Invalid {
                name: name_key,
                message: format!("invalid number `{tok}`"),
            })?;
            if let Some(lon) = pending_lon.take() {
                total_vertices = total_vertices.saturating_add(1);
                if total_vertices > MAX_TOTAL_SHAPE_VERTICES {
                    return Err(ParamError::Invalid {
                        name: name_key,
                        message: format!(
                            "too many total {name_key} vertices (max {MAX_TOTAL_SHAPE_VERTICES})"
                        ),
                    });
                }
                check_lon_lat(name_key, lon, val)?;
                points.push(RawCoord::from_lon_lat(lon, val));
            } else {
                pending_lon = Some(val);
            }
        }

        let weight = if let Some(w) = pending_lon {
            if !w.is_finite() {
                return Err(ParamError::Invalid {
                    name: name_key,
                    message: format!("non-finite weight `{w}`"),
                });
            }
            if w < 0.0 { None } else { Some(w) }
        } else {
            None
        };

        if points.len() < min_points {
            return Err(ParamError::Invalid {
                name: name_key,
                message: format!("need at least {min_points} coordinate pairs"),
            });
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
        if pois.len() >= MAX_POIS {
            return Err(ParamError::Invalid {
                name: "pois",
                message: format!("too many POIs (max {MAX_POIS})"),
            });
        }
        let mut fields = part.splitn(3, ',');
        let (lon, lat) = parse_coord_pair(
            "pois",
            fields.next().unwrap_or(""),
            fields.next().unwrap_or(""),
            part,
        )?;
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
pub fn parse_route_params(
    params: &HashMap<String, String>,
) -> Result<ParsedRouteParams, ParamError> {
    let lonlats = get_nonempty(params, "lonlats").ok_or(ParamError::Missing("lonlats"))?;
    let profile = get_nonempty(params, "profile")
        .ok_or(ParamError::Missing("profile"))?
        .to_owned();

    let mut waypoints = parse_lonlats(lonlats)?;

    // Apply `straight=idx1,idx2,...` direct routing indices
    if let Some(straight) = get_nonempty(params, "straight") {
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

    request.nogos = parse_nogo_lists(params)?;
    if let Some(n) = get_nonempty(params, "nogos") {
        add_nogos(n, &mut request.nogos)?;
    }
    if let Some(p) = get_nonempty(params, "polylines") {
        request.nogos.extend(parse_nogo_shapes(p, false)?);
    }
    if let Some(p) = get_nonempty(params, "polygons") {
        request.nogos.extend(parse_nogo_shapes(p, true)?);
    }
    if let Some(p) = get_nonempty(params, "pois") {
        request.pois = parse_pois(p)?;
    }

    if let Some(idx) = parse_opt_param::<i32>(params, "alternativeidx", "integer")? {
        request.alternative_idx = idx.clamp(0, 3) as u8;
    }

    let explicit_format = get_nonempty(params, "format").map(|fmt| {
        let f = OutputFormat::parse(fmt);
        request.format = f;
        f
    });

    if let Some(tn) = get_nonempty(params, "trackname") {
        let clean = sanitize_track_name(tn);
        if !clean.is_empty() {
            request.track_name = Some(clean);
        }
    }

    request.export_waypoints = parse_bool_flag(params, "exportWaypoints");
    request.export_corrected_waypoints = parse_bool_flag(params, "exportCorrectedWaypoints");

    if let Some(code) = parse_opt_param::<i32>(params, "timode", "integer")? {
        request.turn_instruction_mode = Some(TurnInstructionMode::from_code(code));
    }

    if let Some(deg) = parse_opt_param::<f32>(params, "heading", "float")? {
        if !deg.is_finite() || !(-360.0..=360.0).contains(&deg) {
            return Err(ParamError::Invalid {
                name: "heading",
                message: format!("must be finite and in [-360, 360], got `{deg}`"),
            });
        }
        request.heading = Some(deg.round() as i32);
    }

    if let Some(code) = parse_opt_param::<i32>(params, "engineMode", "integer")? {
        request.engine_mode = EngineMode::from_code(code);
    }

    let name = or_upstream(params, "roundtripDistance", "roundTripDistance");
    if let Some(dist_m) = parse_opt_param::<f64>(params, name, "float")? {
        if !dist_m.is_finite() || dist_m <= 0.0 || dist_m > 100_000.0 {
            return Err(ParamError::Invalid {
                name,
                message: format!("must be finite and in (0, 100000] meters, got `{dist_m}`"),
            });
        }
        request.roundtrip_distance_m = Some(dist_m);
    }

    let name = or_upstream(params, "roundtripDirection", "direction");
    if let Some(deg) = parse_opt_param::<f64>(params, name, "float")? {
        if !deg.is_finite() || !(-360.0..=360.0).contains(&deg) {
            return Err(ParamError::Invalid {
                name,
                message: format!("must be finite and in [-360, 360], got `{deg}`"),
            });
        }
        request.roundtrip_direction_deg = Some(deg);
    }

    let name = or_upstream(params, "roundtripPoints", "roundTripPoints");
    if let Some(pts) = parse_opt_param::<usize>(params, name, "integer")? {
        if !(3..=12).contains(&pts) {
            return Err(ParamError::Invalid {
                name,
                message: format!("must be between 3 and 12, got `{pts}`"),
            });
        }
        request.roundtrip_points = Some(pts);
    }

    let name = or_upstream(params, "allowSameway", "allowSamewayback");
    request.allow_same_way_back = parse_bool_flag(params, name);

    // Collect `profile:<key>=<val>` dynamic overrides
    let mut profile_overrides = HashMap::new();
    for (k, v) in params {
        if let Some(key) = k.strip_prefix("profile:")
            && !key.is_empty()
        {
            if profile_overrides.len() >= MAX_PROFILE_OVERRIDES {
                return Err(ParamError::Invalid {
                    name: "profile:",
                    message: format!("too many profile overrides (max {MAX_PROFILE_OVERRIDES})"),
                });
            }
            if key.len() > MAX_OVERRIDE_KV_LEN || v.len() > MAX_OVERRIDE_KV_LEN {
                return Err(ParamError::Invalid {
                    name: "profile:",
                    message: format!(
                        "override key and value must be at most {MAX_OVERRIDE_KV_LEN} bytes"
                    ),
                });
            }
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
            parsed
                .profile_overrides
                .get("avoid_unsafe")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            parsed.request.track_name.as_deref(),
            Some("My Route ..2026")
        );
    }

    #[test]
    fn older_nogo_lists_mean_the_same_as_nogos() {
        let parse = |extra: &[(&str, &str)]| {
            let mut pairs = vec![("lonlats", "8.68,50.11|8.24,50.07"), ("profile", "trekking")];
            pairs.extend(extra);
            parse_route_params(&params_from(&pairs)).map(|parsed| parsed.request.nogos)
        };
        let lists = [("nogoLons", "8.5,8.6"), ("nogoLats", "50.1,50.2"), ("nogoRadi", "150,75.5")];
        let nogos = [("nogos", "8.5,50.1,150|8.6,50.2,75.5")];
        assert_eq!(
            format!("{:?}", parse(&lists).unwrap()),
            format!("{:?}", parse(&nogos).unwrap())
        );
        // Both spellings together add up.
        assert_eq!(parse(&[&lists[..], &nogos[..]].concat()).unwrap().len(), 4);
        let circles = |n: usize| vec!["8.5,50.1,150"; n].join("|");
        let most = circles(MAX_NOGOS - 2);
        assert_eq!(parse(&[&lists[..], &[("nogos", &most)]].concat()).unwrap().len(), MAX_NOGOS);
        let too_many = circles(MAX_NOGOS - 1);
        assert!(parse(&[&lists[..], &[("nogos", &too_many)]].concat()).is_err());

        for incomplete in [&lists[..1], &lists[1..], &[lists[0], lists[1], ("nogoRadi", "150")]] {
            assert!(parse(incomplete).is_err(), "{incomplete:?}");
        }
        assert!(parse(&[lists[0], lists[1], ("nogoRadi", "150,x")]).is_err());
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

        let oob = params_from(&[("lonlats", "250.0,50.0|8.2,50.0"), ("profile", "trekking")]);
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
        assert_eq!(
            parsed.get("lonlats").map(String::as_str),
            Some("8.6,50.1|8.2,50.0")
        );
        assert_eq!(
            parsed.get("trackname").map(String::as_str),
            Some("My Track")
        );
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

    #[test]
    fn accepts_upstream_names_of_roundtrip_parameters() {
        let mut map = params_from(&[
            ("lonlats", "8.682100,50.110900"),
            ("profile", "trekking"),
            ("engineMode", "4"),
            ("roundTripDistance", "6000"),
            ("direction", "90"),
            ("roundTripPoints", "4"),
            ("allowSamewayback", "1"),
        ]);
        let request = parse_route_params(&map).expect("upstream names").request;
        assert_eq!(request.roundtrip_distance_m, Some(6000.0));
        assert_eq!(request.roundtrip_direction_deg, Some(90.0));
        assert_eq!(request.roundtrip_points, Some(4));
        assert!(request.allow_same_way_back);

        map.insert("roundtripDistance".into(), "2000".into());
        let request = parse_route_params(&map).expect("both names").request;
        assert_eq!(request.roundtrip_distance_m, Some(2000.0), "our name comes first");

        map.remove("roundtripDistance");
        map.insert("roundTripDistance".into(), "-1".into());
        let error = parse_route_params(&map).unwrap_err().to_string();
        assert!(error.contains("roundTripDistance"), "{error}");
    }

    #[test]
    fn rejects_non_finite_nogo_weights_and_allows_negative_hard_nogo() {
        for bad_w in ["inf", "-inf", "NaN", "infinity"] {
            assert!(
                parse_nogos(&format!("8.5,50.1,100,{bad_w}")).is_err(),
                "expected parse_nogos to reject weight={bad_w}"
            );
            assert!(
                parse_nogo_shapes(&format!("8.5,50.1,8.6,50.1,{bad_w}"), false).is_err(),
                "expected parse_nogo_shapes polyline to reject weight={bad_w}"
            );
            assert!(
                parse_nogo_shapes(&format!("8.5,50.1,8.6,50.1,8.6,50.2,{bad_w}"), true).is_err(),
                "expected parse_nogo_shapes polygon to reject weight={bad_w}"
            );
        }

        let hard_circle =
            parse_nogos("8.5,50.1,100,-1").expect("negative finite weight is hard nogo");
        assert_eq!(hard_circle[0].weight, None);

        let hard_poly =
            parse_nogo_shapes("8.5,50.1,8.6,50.1,8.6,50.2,-5", true).expect("hard polygon");
        assert_eq!(hard_poly[0].weight, None);

        let soft_circle = parse_nogos("8.5,50.1,100,250.5").expect("soft circle");
        assert_eq!(soft_circle[0].weight, Some(250.5));
    }

    #[test]
    fn enforces_dos_bounds_and_heading_range() {
        // Waypoint cap
        let many_wpts = (0..=MAX_WAYPOINTS)
            .map(|i| format!("{:.4},50.0", 8.0 + (i as f64) * 0.0001))
            .collect::<Vec<_>>()
            .join("|");
        assert!(parse_lonlats(&many_wpts).is_err());

        // Nogo circle cap & radius cap
        let many_nogos = (0..=MAX_NOGOS)
            .map(|i| format!("{:.4},50.0,10", 8.0 + (i as f64) * 0.0001))
            .collect::<Vec<_>>()
            .join("|");
        assert!(parse_nogos(&many_nogos).is_err());
        assert!(parse_nogos(&format!("8.5,50.1,{}", MAX_NOGO_RADIUS_M + 1.0)).is_err());

        // Nogo shape count cap & total vertex cap
        let many_shapes = (0..=MAX_NOGO_SHAPES)
            .map(|_| "8.5,50.1,8.6,50.1")
            .collect::<Vec<_>>()
            .join("|");
        assert!(parse_nogo_shapes(&many_shapes, false).is_err());

        let too_many_verts = (0..=(MAX_TOTAL_SHAPE_VERTICES))
            .map(|_| "8.5,50.1")
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_nogo_shapes(&too_many_verts, false).is_err());

        // POI cap
        let many_pois = (0..=MAX_POIS)
            .map(|i| format!("8.5,50.1,p{i}"))
            .collect::<Vec<_>>()
            .join("|");
        assert!(parse_pois(&many_pois).is_err());

        // Override count & length caps
        let mut too_many_ov =
            params_from(&[("lonlats", "8.6,50.1|8.7,50.1"), ("profile", "trekking")]);
        for i in 0..=MAX_PROFILE_OVERRIDES {
            too_many_ov.insert(format!("profile:k{i}"), "1".to_owned());
        }
        assert!(parse_route_params(&too_many_ov).is_err());

        let long_val = "x".repeat(MAX_OVERRIDE_KV_LEN + 1);
        let long_ov = params_from(&[
            ("lonlats", "8.6,50.1|8.7,50.1"),
            ("profile", "trekking"),
            ("profile:k", &long_val),
        ]);
        assert!(parse_route_params(&long_ov).is_err());

        // Trackname truncation
        let long_tn = "a".repeat(MAX_TRACKNAME_LEN + 50);
        let tn_params = params_from(&[
            ("lonlats", "8.6,50.1|8.7,50.1"),
            ("profile", "trekking"),
            ("trackname", &long_tn),
        ]);
        let parsed = parse_route_params(&tn_params).expect("long trackname truncated");
        assert_eq!(parsed.request.track_name.unwrap().len(), MAX_TRACKNAME_LEN);

        // Heading range check
        for bad_h in ["-360.1", "360.1", "999", "inf"] {
            let map = params_from(&[
                ("lonlats", "8.6,50.1|8.7,50.1"),
                ("profile", "trekking"),
                ("heading", bad_h),
            ]);
            assert!(
                parse_route_params(&map).is_err(),
                "expected heading={bad_h} to be rejected"
            );
        }
        let ok_h = params_from(&[
            ("lonlats", "8.6,50.1|8.7,50.1"),
            ("profile", "trekking"),
            ("heading", "-360"),
        ]);
        assert_eq!(
            parse_route_params(&ok_h).unwrap().request.heading,
            Some(-360)
        );
    }

    #[test]
    fn try_parse_form_urlencoded_rejects_excess_fields_and_long_keys() {
        let mut map = HashMap::new();
        let exact = (0..MAX_FORM_PARAMS)
            .map(|i| format!("k{i}=v"))
            .collect::<Vec<_>>()
            .join("&");
        assert!(try_parse_form_urlencoded_into(&format!("&&{exact}&&"), &mut map).is_ok());
        assert_eq!(map.len(), MAX_FORM_PARAMS);

        let too_many = format!("{exact}&overflow=1");
        let mut map = HashMap::new();
        let err = try_parse_form_urlencoded_into(&too_many, &mut map).unwrap_err();
        assert!(err.to_string().contains("too many form parameters"), "{err}");

        // Exact decoded key length (percent-encoded raw length > 256) is allowed.
        let encoded_exact = "%61".repeat(MAX_FORM_KEY_LEN);
        let mut map = HashMap::new();
        assert!(try_parse_form_urlencoded_into(&format!("{encoded_exact}=ok"), &mut map).is_ok());
        assert_eq!(map.get(&"a".repeat(MAX_FORM_KEY_LEN)).map(String::as_str), Some("ok"));

        // Decoded key length exceeding cap is rejected.
        let long_key = "k".repeat(MAX_FORM_KEY_LEN + 1);
        let mut map = HashMap::new();
        assert!(try_parse_form_urlencoded_into(&format!("{long_key}=v"), &mut map).is_err());

        // Raw key exceeding 3x cap is rejected before decoding.
        let huge_encoded = "%61".repeat(MAX_FORM_KEY_LEN + 1);
        let mut map = HashMap::new();
        assert!(try_parse_form_urlencoded_into(&format!("{huge_encoded}=v"), &mut map).is_err());
    }
}

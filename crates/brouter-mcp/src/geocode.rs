//! Geocoding client for the MCP `geocode` tool (OSM Photon with optional rate-limited Nominatim fallback).

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::types::{BoundingBox, GeocodeHit, GeocodeRequest, GeocodeResponse, is_valid_lon_lat};

/// Default OSM Photon geocoding endpoint.
pub const DEFAULT_PHOTON_URL: &str = "https://photon.komoot.io/api";
/// Default OSM Nominatim fallback endpoint (opt-in only, strictly rate-limited to <= 1 req/s).
pub const DEFAULT_NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";
/// Required OpenStreetMap data attribution string.
pub const OSM_ATTRIBUTION: &str = "Data © OpenStreetMap contributors";

const MAX_RESPONSE_BYTES: usize = 1024 * 1024; // 1 MiB safety cap
const NOMINATIM_MIN_INTERVAL: Duration = Duration::from_millis(1100);
const NOMINATIM_VIEWBOX_HALF_DEG: f64 = 0.5;

#[derive(Debug)]
struct GeocodeError {
    message: String,
    retryable: bool,
}

impl GeocodeError {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }

    fn non_retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

fn is_valid_lang_tag(lang: &str) -> bool {
    let bytes = lang.as_bytes();
    (2..=16).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        && !lang.contains("--")
}

fn valid_bbox(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Option<BoundingBox> {
    if is_valid_lon_lat(min_lon, min_lat) && is_valid_lon_lat(max_lon, max_lat) {
        Some(BoundingBox {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        })
    } else {
        None
    }
}

fn nominatim_viewbox(bias_lon: f64, bias_lat: f64) -> String {
    let west = (bias_lon - NOMINATIM_VIEWBOX_HALF_DEG).clamp(-180.0, 180.0);
    let east = (bias_lon + NOMINATIM_VIEWBOX_HALF_DEG).clamp(-180.0, 180.0);
    let south = (bias_lat - NOMINATIM_VIEWBOX_HALF_DEG).clamp(-90.0, 90.0);
    let north = (bias_lat + NOMINATIM_VIEWBOX_HALF_DEG).clamp(-90.0, 90.0);
    format!("{west:.6},{north:.6},{east:.6},{south:.6}")
}

static NOMINATIM_GATE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

/// Builds a bounded, no-redirect `reqwest::Client` for geocoding requests.
pub fn build_geocode_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!(
            "brouter-rust/{} (+https://github.com/jb381/brouter-rust)",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .map_err(|e| format!("failed to initialize HTTP client: {e}"))
}

/// Validates and runs a geocoding query against Photon (with optional rate-limited Nominatim
/// fallback when `allow_nominatim_fallback` is `true` and no custom base URL is configured).
pub async fn run_geocode(
    client: &Client,
    req: &GeocodeRequest,
    custom_base_url: Option<&str>,
    allow_nominatim_fallback: bool,
    ct: &CancellationToken,
) -> Result<GeocodeResponse, String> {
    let query = req.query.trim();
    let char_len = query.chars().count();
    if char_len == 0 || char_len > 200 {
        return Err("query must be between 1 and 200 characters".to_owned());
    }
    let limit = req.limit.clamp(1, 10);
    if req.bias_lon.is_some() != req.bias_lat.is_some() {
        return Err("bias_lon and bias_lat must both be provided together".to_owned());
    }
    if let (Some(lon), Some(lat)) = (req.bias_lon, req.bias_lat)
        && !is_valid_lon_lat(lon, lat)
    {
        return Err("bias_lon must be in [-180, 180] and bias_lat in [-90, 90]".to_owned());
    }
    if let Some(lang) = &req.lang
        && !is_valid_lang_tag(lang)
    {
        return Err("lang must be a valid language tag (e.g. 'en', 'de')".to_owned());
    }

    let photon_url = custom_base_url.unwrap_or(DEFAULT_PHOTON_URL);
    match query_photon(client, photon_url, query, limit, req, ct).await {
        Ok(results) => Ok(GeocodeResponse {
            query: query.to_owned(),
            provider: "photon".to_owned(),
            attribution: OSM_ATTRIBUTION.to_owned(),
            results,
        }),
        Err(photon_err) => {
            if ct.is_cancelled() {
                return Err("operation cancelled".to_owned());
            }
            if !photon_err.retryable || !allow_nominatim_fallback || custom_base_url.is_some() {
                return Err(photon_err.message);
            }
            tracing::warn!(error = %photon_err.message, "Photon geocoding failed; falling back to rate-limited Nominatim");
            let results = query_nominatim(client, DEFAULT_NOMINATIM_URL, query, limit, req, ct)
                .await
                .map_err(|nom_err| {
                    format!(
                        "geocoding failed (photon: {}; nominatim: {nom_err})",
                        photon_err.message
                    )
                })?;
            Ok(GeocodeResponse {
                query: query.to_owned(),
                provider: "nominatim".to_owned(),
                attribution: OSM_ATTRIBUTION.to_owned(),
                results,
            })
        }
    }
}

async fn fetch_bounded_bytes(
    req: reqwest::RequestBuilder,
    ct: &CancellationToken,
) -> Result<Vec<u8>, GeocodeError> {
    let mut resp = tokio::select! {
        biased;
        () = ct.cancelled() => return Err(GeocodeError::non_retryable("operation cancelled")),
        res = req.send() => res.map_err(|e| GeocodeError::retryable(format!("HTTP request failed: {e}")))?,
    };

    let status = resp.status();
    if !status.is_success() {
        let retryable = status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        let msg = format!("geocoder returned HTTP {}", status.as_u16());
        return Err(if retryable {
            GeocodeError::retryable(msg)
        } else {
            GeocodeError::non_retryable(msg)
        });
    }

    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = ct.cancelled() => return Err(GeocodeError::non_retryable("operation cancelled")),
            res = resp.chunk() => res.map_err(|e| GeocodeError::retryable(format!("failed reading response body: {e}")))?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        if body.len().saturating_add(bytes.len()) > MAX_RESPONSE_BYTES {
            return Err(GeocodeError::non_retryable(
                "geocoder response exceeded 1 MiB limit",
            ));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

#[derive(Debug, Default)]
struct PhotonProperties {
    name: Option<String>,
    street: Option<String>,
    housenumber: Option<String>,
    city: Option<String>,
    state: Option<String>,
    country: Option<String>,
    osm_type: Option<String>,
    osm_key: Option<String>,
    osm_value: Option<String>,
    extent: Option<[f64; 4]>,
}

fn parse_photon_properties(value: Option<&serde_json::Value>) -> PhotonProperties {
    let Some(map) = value.and_then(serde_json::Value::as_object) else {
        return PhotonProperties::default();
    };
    let opt_str = |key: &str| {
        map.get(key)
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
    };
    let extent = map
        .get("extent")
        .and_then(serde_json::Value::as_array)
        .filter(|arr| arr.len() == 4)
        .and_then(|arr| {
            Some([
                arr[0].as_f64()?,
                arr[1].as_f64()?,
                arr[2].as_f64()?,
                arr[3].as_f64()?,
            ])
        });
    PhotonProperties {
        name: opt_str("name"),
        street: opt_str("street"),
        housenumber: opt_str("housenumber"),
        city: opt_str("city"),
        state: opt_str("state"),
        country: opt_str("country"),
        osm_type: opt_str("osm_type"),
        osm_key: opt_str("osm_key"),
        osm_value: opt_str("osm_value"),
        extent,
    }
}

fn parse_photon_response(bytes: &[u8], limit: usize) -> Result<Vec<GeocodeHit>, GeocodeError> {
    let parsed: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| GeocodeError::retryable(format!("invalid Photon JSON: {e}")))?;
    let Some(features) = parsed.get("features").and_then(serde_json::Value::as_array) else {
        return Ok(Vec::new());
    };

    let mut hits = Vec::with_capacity(limit.min(features.len()));
    for f in features {
        if hits.len() >= limit {
            break;
        }
        let Some(geom) = f.get("geometry") else {
            continue;
        };
        if let Some(gtype) = geom.get("type").and_then(serde_json::Value::as_str)
            && gtype != "Point"
        {
            continue;
        }
        let Some(coords) = geom.get("coordinates").and_then(serde_json::Value::as_array) else {
            continue;
        };
        if coords.len() < 2 {
            continue;
        }
        let (Some(lon), Some(lat)) = (coords[0].as_f64(), coords[1].as_f64()) else {
            continue;
        };
        if !is_valid_lon_lat(lon, lat) {
            continue;
        }
        let p = parse_photon_properties(f.get("properties"));
        let name = build_photon_label(&p);
        let bbox = p
            .extent
            .and_then(|[a, b, c, d]| valid_bbox(a.min(c), b.min(d), a.max(c), b.max(d)));
        hits.push(GeocodeHit {
            name,
            lon,
            lat,
            city: p.city,
            state: p.state,
            country: p.country,
            osm_type: p.osm_type,
            osm_key: p.osm_key,
            osm_value: p.osm_value,
            bbox,
        });
    }
    Ok(hits)
}

async fn query_photon(
    client: &Client,
    base_url: &str,
    query: &str,
    limit: usize,
    req: &GeocodeRequest,
    ct: &CancellationToken,
) -> Result<Vec<GeocodeHit>, GeocodeError> {
    let mut params: Vec<(&str, String)> = vec![
        ("q", query.to_owned()),
        ("limit", limit.to_string()),
    ];
    if let (Some(lon), Some(lat)) = (req.bias_lon, req.bias_lat) {
        params.push(("lon", format!("{lon:.6}")));
        params.push(("lat", format!("{lat:.6}")));
    }
    if let Some(lang) = &req.lang {
        params.push(("lang", lang.clone()));
    }

    let bytes = fetch_bounded_bytes(client.get(base_url).query(&params), ct).await?;
    parse_photon_response(&bytes, limit)
}

fn build_photon_label(p: &PhotonProperties) -> String {
    let mut parts = Vec::new();
    if let Some(name) = &p.name
        && !name.is_empty()
    {
        parts.push(name.clone());
    }
    if let Some(street) = &p.street
        && !street.is_empty()
    {
        let addr = match &p.housenumber {
            Some(nr) if !nr.is_empty() => format!("{street} {nr}"),
            _ => street.clone(),
        };
        if !parts.iter().any(|existing| existing == &addr) {
            parts.push(addr);
        }
    }
    for opt in [&p.city, &p.state, &p.country] {
        if let Some(s) = opt
            && !s.is_empty()
            && !parts.iter().any(|existing| existing == s)
        {
            parts.push(s.clone());
        }
    }
    if parts.is_empty() {
        "Unnamed place".to_owned()
    } else {
        parts.join(", ")
    }
}

#[derive(Debug, Deserialize)]
struct NominatimPlace {
    display_name: Option<String>,
    lon: String,
    lat: String,
    osm_type: Option<String>,
    category: Option<String>,
    #[serde(rename = "type")]
    place_type: Option<String>,
    boundingbox: Option<[String; 4]>,
}

async fn acquire_nominatim_slot(ct: &CancellationToken) -> Result<(), String> {
    let gate = NOMINATIM_GATE.get_or_init(|| Mutex::new(None));
    let mut guard = tokio::select! {
        biased;
        () = ct.cancelled() => return Err("operation cancelled".to_owned()),
        g = gate.lock() => g,
    };
    if let Some(last) = *guard {
        let next_allowed = last + NOMINATIM_MIN_INTERVAL;
        let now = Instant::now();
        if next_allowed > now {
            tokio::select! {
                biased;
                () = ct.cancelled() => return Err("operation cancelled".to_owned()),
                () = tokio::time::sleep_until(next_allowed) => {},
            }
        }
    }
    *guard = Some(Instant::now());
    Ok(())
}

async fn query_nominatim(
    client: &Client,
    base_url: &str,
    query: &str,
    limit: usize,
    req: &GeocodeRequest,
    ct: &CancellationToken,
) -> Result<Vec<GeocodeHit>, String> {
    acquire_nominatim_slot(ct).await?;

    let mut params: Vec<(&str, String)> = vec![
        ("q", query.to_owned()),
        ("format", "jsonv2".to_owned()),
        ("limit", limit.to_string()),
    ];
    if let (Some(lon), Some(lat)) = (req.bias_lon, req.bias_lat) {
        params.push(("viewbox", nominatim_viewbox(lon, lat)));
        params.push(("bounded", "0".to_owned()));
    }
    let mut builder = client.get(base_url).query(&params);
    if let Some(lang) = &req.lang {
        builder = builder.header("Accept-Language", lang.as_str());
    }

    let bytes = fetch_bounded_bytes(builder, ct)
        .await
        .map_err(|e| e.message)?;
    let parsed: Vec<NominatimPlace> =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid Nominatim JSON: {e}"))?;

    let mut hits = Vec::with_capacity(limit.min(parsed.len()));
    for place in parsed {
        if hits.len() >= limit {
            break;
        }
        let Ok(lon) = place.lon.parse::<f64>() else {
            continue;
        };
        let Ok(lat) = place.lat.parse::<f64>() else {
            continue;
        };
        if !is_valid_lon_lat(lon, lat) {
            continue;
        }
        let bbox = place.boundingbox.and_then(|[s, n, w, e]| {
            let s = s.parse::<f64>().ok()?;
            let n = n.parse::<f64>().ok()?;
            let w = w.parse::<f64>().ok()?;
            let e = e.parse::<f64>().ok()?;
            valid_bbox(w.min(e), s.min(n), w.max(e), s.max(n))
        });
        hits.push(GeocodeHit {
            name: place
                .display_name
                .unwrap_or_else(|| "Unnamed place".to_owned()),
            lon,
            lat,
            city: None,
            state: None,
            country: None,
            osm_type: place.osm_type,
            osm_key: place.category,
            osm_value: place.place_type,
            bbox,
        });
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_tag_rejects_degenerate_values() {
        for bad in ["", "a", "--", "-en", "en-", "en--US", "en_US", "a".repeat(17).as_str()] {
            assert!(!is_valid_lang_tag(bad), "expected lang={bad:?} to be rejected");
        }
        for good in ["en", "de", "en-US", "zh-Hant"] {
            assert!(is_valid_lang_tag(good), "expected lang={good:?} to be accepted");
        }
    }

    #[test]
    fn photon_parser_skips_malformed_features_and_invalid_bbox() {
        let payload = serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "LineString", "coordinates": [[8.0, 50.0], [8.1, 50.1]] },
                    "properties": { "name": "Bad Line" }
                },
                {
                    "type": "Feature",
                    "geometry": null,
                    "properties": { "name": "Null Geom" }
                },
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [8.68, 50.11] },
                    "properties": { "name": "Frankfurt", "extent": [999.0, 50.0, 8.7, 50.2] }
                }
            ]
        });
        let hits = parse_photon_response(&serde_json::to_vec(&payload).unwrap(), 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Frankfurt");
        assert!(hits[0].bbox.is_none(), "out-of-bounds bbox should be dropped");
    }

    #[test]
    fn photon_parser_preserves_fields_when_extent_is_malformed() {
        let payload = serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [8.68, 50.11] },
                    "properties": {
                        "name": "Main Tower",
                        "city": "Frankfurt",
                        "country": "Germany",
                        "extent": [8.67, 50.10, 8.69]
                    }
                }
            ]
        });
        let hits = parse_photon_response(&serde_json::to_vec(&payload).unwrap(), 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Main Tower, Frankfurt, Germany");
        assert_eq!(hits[0].city.as_deref(), Some("Frankfurt"));
        assert_eq!(hits[0].country.as_deref(), Some("Germany"));
        assert!(hits[0].bbox.is_none(), "3-element extent should only drop bbox");
    }

    #[test]
    fn nominatim_viewbox_clamps_to_wgs84() {
        assert_eq!(
            nominatim_viewbox(8.68, 50.11),
            "8.180000,50.610000,9.180000,49.610000"
        );
        assert_eq!(
            nominatim_viewbox(-179.9, 89.9),
            "-180.000000,90.000000,-179.400000,89.400000"
        );
    }

    #[tokio::test]
    async fn photon_400_is_not_retried_and_returns_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
        });

        let client = build_geocode_client().unwrap();
        let req = GeocodeRequest {
            query: "test".to_owned(),
            limit: 3,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let err = query_photon(
            &client,
            &format!("http://{addr}/api"),
            "test",
            3,
            &req,
            &CancellationToken::new(),
        )
        .await
        .expect_err("HTTP 400 should fail");
        assert!(!err.retryable, "HTTP 400 must not be marked retryable");
        let _ = server.await;
    }
}

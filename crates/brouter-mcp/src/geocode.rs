//! Geocoding client for the MCP `geocode` tool (OSM Photon with optional rate-limited Nominatim fallback).

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::types::{BoundingBox, GeocodeHit, GeocodeRequest, GeocodeResponse};

/// Default OSM Photon geocoding endpoint.
pub const DEFAULT_PHOTON_URL: &str = "https://photon.komoot.io/api";
/// Default OSM Nominatim fallback endpoint (opt-in only, strictly rate-limited to <= 1 req/s).
pub const DEFAULT_NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";
/// Required OpenStreetMap data attribution string.
pub const OSM_ATTRIBUTION: &str = "Data © OpenStreetMap contributors";

const MAX_RESPONSE_BYTES: usize = 1024 * 1024; // 1 MiB safety cap
const NOMINATIM_MIN_INTERVAL: Duration = Duration::from_millis(1100);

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
        && (!lon.is_finite()
            || !lat.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat))
    {
        return Err("bias_lon must be in [-180, 180] and bias_lat in [-90, 90]".to_owned());
    }
    if let Some(lang) = &req.lang {
        let valid_lang = (2..=16).contains(&lang.len())
            && lang
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid_lang {
            return Err("lang must be a valid language tag (e.g. 'en', 'de')".to_owned());
        }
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
            if !allow_nominatim_fallback || custom_base_url.is_some() {
                return Err(photon_err);
            }
            tracing::warn!(error = %photon_err, "Photon geocoding failed; falling back to rate-limited Nominatim");
            let results = query_nominatim(client, DEFAULT_NOMINATIM_URL, query, limit, req, ct)
                .await
                .map_err(|nom_err| {
                    format!("geocoding failed (photon: {photon_err}; nominatim: {nom_err})")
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
) -> Result<Vec<u8>, String> {
    let mut resp = tokio::select! {
        biased;
        () = ct.cancelled() => return Err("operation cancelled".to_owned()),
        res = req.send() => res.map_err(|e| format!("HTTP request failed: {e}"))?,
    };

    let status = resp.status();
    if !status.is_success() {
        return Err(format!("geocoder returned HTTP {}", status.as_u16()));
    }

    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = ct.cancelled() => return Err("operation cancelled".to_owned()),
            res = resp.chunk() => res.map_err(|e| format!("failed reading response body: {e}"))?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        if body.len().saturating_add(bytes.len()) > MAX_RESPONSE_BYTES {
            return Err("geocoder response exceeded 1 MiB limit".to_owned());
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

#[derive(Debug, Deserialize)]
struct PhotonResponse {
    #[serde(default)]
    features: Vec<PhotonFeature>,
}

#[derive(Debug, Deserialize)]
struct PhotonFeature {
    geometry: PhotonGeometry,
    #[serde(default)]
    properties: PhotonProperties,
}

#[derive(Debug, Deserialize)]
struct PhotonGeometry {
    coordinates: [f64; 2],
}

#[derive(Debug, Default, Deserialize)]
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

async fn query_photon(
    client: &Client,
    base_url: &str,
    query: &str,
    limit: usize,
    req: &GeocodeRequest,
    ct: &CancellationToken,
) -> Result<Vec<GeocodeHit>, String> {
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
    let parsed: PhotonResponse =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid Photon JSON: {e}"))?;

    let mut hits = Vec::with_capacity(limit.min(parsed.features.len()));
    for f in parsed.features {
        if hits.len() >= limit {
            break;
        }
        let [lon, lat] = f.geometry.coordinates;
        if !lon.is_finite()
            || !lat.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat)
        {
            continue;
        }
        let p = f.properties;
        let name = build_photon_label(&p);
        let bbox = p.extent.and_then(|[a, b, c, d]| {
            if [a, b, c, d].iter().all(|v| v.is_finite()) {
                Some(BoundingBox {
                    min_lon: a.min(c),
                    min_lat: b.min(d),
                    max_lon: a.max(c),
                    max_lat: b.max(d),
                })
            } else {
                None
            }
        });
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

    let mut builder = client.get(base_url).query(&[
        ("q", query),
        ("format", "jsonv2"),
        ("limit", &limit.to_string()),
    ]);
    if let Some(lang) = &req.lang {
        builder = builder.header("Accept-Language", lang.as_str());
    }

    let bytes = fetch_bounded_bytes(builder, ct).await?;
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
        if !lon.is_finite()
            || !lat.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat)
        {
            continue;
        }
        let bbox = place.boundingbox.and_then(|[s, n, w, e]| {
            let s = s.parse::<f64>().ok()?;
            let n = n.parse::<f64>().ok()?;
            let w = w.parse::<f64>().ok()?;
            let e = e.parse::<f64>().ok()?;
            if [s, n, w, e].iter().all(|v| v.is_finite()) {
                Some(BoundingBox {
                    min_lon: w.min(e),
                    min_lat: s.min(n),
                    max_lon: w.max(e),
                    max_lat: s.max(n),
                })
            } else {
                None
            }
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

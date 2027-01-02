//! Geocoding client for the MCP `geocode` tool (OSM Photon with optional rate-limited Nominatim fallback).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant as StdInstant};

use reqwest::Client;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize as DeriveDeserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::types::{BoundingBox, GeocodeHit, GeocodeRequest, GeocodeResponse, is_valid_lon_lat};

/// Default OSM Photon geocoding endpoint.
pub const DEFAULT_PHOTON_URL: &str = "https://photon.komoot.io/api";
/// Default OSM Nominatim fallback endpoint (opt-in only, strictly rate-limited to <= 1 req/s).
pub const DEFAULT_NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";
/// Required OpenStreetMap data attribution string.
pub const OSM_ATTRIBUTION: &str = "Data © OpenStreetMap contributors";

/// Default maximum number of cached geocode responses per server instance.
pub const DEFAULT_GEOCODE_CACHE_CAPACITY: usize = 256;
/// Default TTL for cached geocode responses (10 minutes).
pub const DEFAULT_GEOCODE_CACHE_TTL: Duration = Duration::from_secs(600);

const MAX_RESPONSE_BYTES: usize = 1024 * 1024; // 1 MiB safety cap
const NOMINATIM_MIN_INTERVAL: Duration = Duration::from_millis(1100);
const NOMINATIM_VIEWBOX_HALF_DEG: f64 = 0.5;
const BIAS_CACHE_QUANT_SCALE: f64 = 10_000.0; // ~11 m precision for cache-key deduplication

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

fn normalize_query_key(trimmed_query: &str) -> String {
    let mut out = String::with_capacity(trimmed_query.len());
    for (idx, word) in trimmed_query.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        for ch in word.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Normalized, hashable key identifying one validated geocoding request in [`GeocodeCache`].
///
/// Queries are lower-cased with collapsed whitespace, bias coordinates are quantized to
/// `1e-4` degrees, and language tags are normalized so equivalent requests share a cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GeocodeCacheKey {
    query: String,
    limit: usize,
    bias: Option<(i32, i32)>,
    lang: Option<String>,
    base_url: String,
    allow_nominatim_fallback: bool,
}

impl GeocodeCacheKey {
    /// Builds a normalized cache key from a trimmed query, clamped limit, validated request,
    /// Photon base URL, and effective Nominatim fallback policy.
    pub fn from_request(
        trimmed_query: &str,
        limit: usize,
        req: &GeocodeRequest,
        photon_url: &str,
        effective_nominatim_fallback: bool,
    ) -> Self {
        Self::from_validated(
            trimmed_query,
            limit,
            req,
            photon_url,
            effective_nominatim_fallback,
        )
    }

    fn from_validated(
        trimmed_query: &str,
        limit: usize,
        req: &GeocodeRequest,
        photon_url: &str,
        effective_nominatim_fallback: bool,
    ) -> Self {
        let bias = match (req.bias_lon, req.bias_lat) {
            (Some(lon), Some(lat)) => Some((
                (lon * BIAS_CACHE_QUANT_SCALE).round() as i32,
                (lat * BIAS_CACHE_QUANT_SCALE).round() as i32,
            )),
            _ => None,
        };
        Self {
            query: normalize_query_key(trimmed_query),
            limit,
            bias,
            lang: req.lang.as_deref().map(str::to_ascii_lowercase),
            base_url: photon_url.to_owned(),
            allow_nominatim_fallback: effective_nominatim_fallback,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedGeocode {
    provider: &'static str,
    results: Vec<GeocodeHit>,
}

impl CachedGeocode {
    fn into_response(self, caller_trimmed_query: &str) -> GeocodeResponse {
        GeocodeResponse {
            query: caller_trimmed_query.to_owned(),
            provider: self.provider.to_owned(),
            attribution: OSM_ATTRIBUTION.to_owned(),
            results: self.results,
        }
    }
}

struct CacheEntry {
    value: CachedGeocode,
    expires_at: StdInstant,
    last_used: u64,
}

struct CacheInner {
    map: HashMap<GeocodeCacheKey, CacheEntry>,
    next_seq: u64,
}

type ClockFn = Arc<dyn Fn() -> StdInstant + Send + Sync>;

/// Bounded TTL/LRU cache for successful geocoding responses.
///
/// Uses a short synchronous mutex that is never held across `.await` points.
pub struct GeocodeCache {
    inner: StdMutex<CacheInner>,
    capacity: usize,
    ttl: Duration,
    clock: ClockFn,
}

impl fmt::Debug for GeocodeCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .len();
        f.debug_struct("GeocodeCache")
            .field("len", &len)
            .field("capacity", &self.capacity)
            .field("ttl", &self.ttl)
            .finish()
    }
}

impl Default for GeocodeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GeocodeCache {
    /// Creates a cache with default capacity (256 entries) and TTL (10 minutes).
    pub fn new() -> Self {
        Self::with_capacity_and_ttl(DEFAULT_GEOCODE_CACHE_CAPACITY, DEFAULT_GEOCODE_CACHE_TTL)
    }

    /// Creates a cache with custom entry capacity and TTL.
    pub fn with_capacity_and_ttl(capacity: usize, ttl: Duration) -> Self {
        Self::with_clock(capacity, ttl, Arc::new(StdInstant::now))
    }

    pub(crate) fn with_clock(capacity: usize, ttl: Duration, clock: ClockFn) -> Self {
        Self {
            inner: StdMutex::new(CacheInner {
                map: HashMap::with_capacity(capacity.min(64)),
                next_seq: 0,
            }),
            capacity,
            ttl,
            clock,
        }
    }

    fn get(&self, key: &GeocodeCacheKey) -> Option<CachedGeocode> {
        if self.capacity == 0 {
            return None;
        }
        let now = (self.clock)();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = inner
            .map
            .get(key)
            .is_some_and(|entry| now >= entry.expires_at);
        if expired {
            inner.map.remove(key);
            return None;
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1);
        let entry = inner.map.get_mut(key)?;
        entry.last_used = seq;
        Some(entry.value.clone())
    }

    /// Stores pre-parsed geocoding hits under `key` using the standard TTL/LRU eviction rules.
    ///
    /// Empty `results` are ignored, matching the behavior of live geocoding responses.
    pub fn store_results(
        &self,
        key: GeocodeCacheKey,
        provider: &'static str,
        results: Vec<GeocodeHit>,
    ) {
        self.insert(key, CachedGeocode { provider, results });
    }

    /// Looks up a cached entry for `key` and materializes a [`GeocodeResponse`] for
    /// `caller_trimmed_query`, returning `None` on a miss or expired entry.
    pub fn lookup_response(
        &self,
        key: &GeocodeCacheKey,
        caller_trimmed_query: &str,
    ) -> Option<GeocodeResponse> {
        self.get(key).map(|value| value.into_response(caller_trimmed_query))
    }

    fn insert(&self, key: GeocodeCacheKey, value: CachedGeocode) {
        // The lenient Photon parser also returns no hits for a 200 response
        // without a valid features array. Never cache that as a ten-minute miss.
        if self.capacity == 0 || self.ttl.is_zero() || value.results.is_empty() {
            return;
        }
        let now = (self.clock)();
        let expires_at = now + self.ttl;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1);

        if let Some(existing) = inner.map.get_mut(&key) {
            existing.value = value;
            existing.expires_at = expires_at;
            existing.last_used = seq;
            return;
        }

        if inner.map.len() >= self.capacity {
            // Purge expired entries first so dead entries do not evict live ones.
            inner.map.retain(|_, entry| now < entry.expires_at);
            if inner.map.len() >= self.capacity
                && let Some(lru_key) = inner
                    .map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
            {
                inner.map.remove(&lru_key);
            }
        }

        inner.map.insert(
            key,
            CacheEntry {
                value,
                expires_at,
                last_used: seq,
            },
        );
    }
}

/// Rate-limit gate for public Nominatim fallback requests.
///
/// Uses a short synchronous mutex that is never held across `.await` points: callers inspect
/// `last_grant`, release the mutex before sleeping until `last_grant + min_interval`, and recheck
/// on wake. Updating `last_grant` only at grant time guarantees `>= min_interval` spacing between
/// outbound request dispatches without holding the mutex across sleeps or burning slots on
/// cancelled waiters.
struct NominatimGate {
    last_grant: StdMutex<Option<Instant>>,
    min_interval: Duration,
}

impl NominatimGate {
    fn new(min_interval: Duration) -> Self {
        Self {
            last_grant: StdMutex::new(None),
            min_interval,
        }
    }

    fn try_acquire(&self, now: Instant) -> Result<(), Instant> {
        let mut guard = self
            .last_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = *guard {
            let next_allowed = last + self.min_interval;
            if now < next_allowed {
                return Err(next_allowed);
            }
        }
        *guard = Some(now);
        Ok(())
    }

    async fn acquire(&self, ct: &CancellationToken) -> Result<(), String> {
        loop {
            if ct.is_cancelled() {
                return Err("operation cancelled".to_owned());
            }
            let wait_until = match self.try_acquire(Instant::now()) {
                Ok(()) => return Ok(()),
                Err(next_allowed) => next_allowed,
            };
            tokio::select! {
                biased;
                () = ct.cancelled() => return Err("operation cancelled".to_owned()),
                () = tokio::time::sleep_until(wait_until) => {},
            }
        }
    }
}

static NOMINATIM_GATE: OnceLock<NominatimGate> = OnceLock::new();

fn global_nominatim_gate() -> &'static NominatimGate {
    NOMINATIM_GATE.get_or_init(|| NominatimGate::new(NOMINATIM_MIN_INTERVAL))
}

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

fn validate_geocode_request(req: &GeocodeRequest) -> Result<(&str, usize), String> {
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
    Ok((query, limit))
}

async fn acquire_photon_permit(
    permits: &Arc<Semaphore>,
    deadline: Instant,
    timeout_secs: u64,
    ct: &CancellationToken,
) -> Result<OwnedSemaphorePermit, String> {
    tokio::select! {
        biased;
        () = ct.cancelled() => Err("operation cancelled".to_owned()),
        () = tokio::time::sleep_until(deadline) => {
            Err(format!("geocoding timed out waiting for slot after {timeout_secs} s"))
        }
        acq = Arc::clone(permits).acquire_owned() => {
            acq.map_err(|_| "server shutting down".to_owned())
        }
    }
}

/// Validates and runs a geocoding query using a bounded TTL/LRU [`GeocodeCache`] and a
/// Photon-only concurrency semaphore so cache hits bypass permits and Nominatim fallback waits
/// never starve Photon requests.
#[allow(clippy::too_many_arguments)]
pub async fn run_geocode_with_cache(
    client: &Client,
    req: &GeocodeRequest,
    custom_base_url: Option<&str>,
    allow_nominatim_fallback: bool,
    cache: &GeocodeCache,
    photon_permits: &Arc<Semaphore>,
    deadline: Instant,
    timeout_secs: u64,
    ct: &CancellationToken,
) -> Result<GeocodeResponse, String> {
    run_geocode_inner(
        client,
        req,
        custom_base_url,
        allow_nominatim_fallback,
        Some(cache),
        Some((photon_permits, deadline, timeout_secs)),
        DEFAULT_NOMINATIM_URL,
        global_nominatim_gate(),
        ct,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_geocode_inner(
    client: &Client,
    req: &GeocodeRequest,
    custom_base_url: Option<&str>,
    allow_nominatim_fallback: bool,
    cache: Option<&GeocodeCache>,
    photon_gate: Option<(&Arc<Semaphore>, Instant, u64)>,
    nominatim_url: &str,
    nominatim_gate: &NominatimGate,
    ct: &CancellationToken,
) -> Result<GeocodeResponse, String> {
    let (query, limit) = validate_geocode_request(req)?;
    let photon_url = custom_base_url.unwrap_or(DEFAULT_PHOTON_URL);
    let can_fallback = allow_nominatim_fallback && custom_base_url.is_none();

    run_geocode_endpoints(
        client,
        req,
        query,
        limit,
        photon_url,
        can_fallback,
        cache,
        photon_gate,
        nominatim_url,
        nominatim_gate,
        ct,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_geocode_endpoints(
    client: &Client,
    req: &GeocodeRequest,
    query: &str,
    limit: usize,
    photon_url: &str,
    can_fallback: bool,
    cache: Option<&GeocodeCache>,
    photon_gate: Option<(&Arc<Semaphore>, Instant, u64)>,
    nominatim_url: &str,
    nominatim_gate: &NominatimGate,
    ct: &CancellationToken,
) -> Result<GeocodeResponse, String> {
    if ct.is_cancelled() {
        return Err("operation cancelled".to_owned());
    }
    let cache_key = cache.map(|_| {
        GeocodeCacheKey::from_validated(query, limit, req, photon_url, can_fallback)
    });
    if let (Some(cache), Some(key)) = (cache, &cache_key)
        && let Some(hit) = cache.get(key)
    {
        return Ok(hit.into_response(query));
    }

    // Hold a Photon semaphore permit ONLY during the Photon HTTP roundtrip; release it
    // immediately before any Nominatim rate-limit wait or fallback call.
    let photon_result = {
        let _permit = if let Some((permits, deadline, timeout_secs)) = photon_gate {
            Some(acquire_photon_permit(permits, deadline, timeout_secs, ct).await?)
        } else {
            None
        };
        query_photon(client, photon_url, query, limit, req, ct).await
    };

    let photon_err_msg = match photon_result {
        Ok(results) if !results.is_empty() || !can_fallback => {
            let entry = CachedGeocode {
                provider: "photon",
                results,
            };
            if let (Some(cache), Some(key)) = (cache, cache_key) {
                cache.insert(key, entry.clone());
            }
            return Ok(entry.into_response(query));
        }
        Ok(_empty) => {
            if ct.is_cancelled() {
                return Err("operation cancelled".to_owned());
            }
            tracing::debug!(
                query,
                "Photon returned no results; falling back to rate-limited Nominatim"
            );
            None
        }
        Err(photon_err) => {
            if ct.is_cancelled() {
                return Err("operation cancelled".to_owned());
            }
            if !photon_err.retryable || !can_fallback {
                return Err(photon_err.message);
            }
            tracing::warn!(
                error = %photon_err.message,
                "Photon geocoding failed; falling back to rate-limited Nominatim"
            );
            Some(photon_err.message)
        }
    };

    let (provider, results) =
        match query_nominatim(client, nominatim_url, query, limit, req, nominatim_gate, ct).await {
            Ok(results) => ("nominatim", results),
            Err(nom_err) => {
                if ct.is_cancelled() {
                    return Err("operation cancelled".to_owned());
                }
                if let Some(photon_msg) = photon_err_msg {
                    return Err(format!(
                        "geocoding failed (photon: {photon_msg}; nominatim: {nom_err})"
                    ));
                }
                tracing::warn!(
                    query,
                    error = %nom_err,
                    "Nominatim fallback after empty Photon result failed; returning empty result"
                );
                ("photon", Vec::new())
            }
        };
    let entry = CachedGeocode { provider, results };
    if let (Some(cache), Some(key)) = (cache, cache_key) {
        cache.insert(key, entry.clone());
    }
    Ok(entry.into_response(query))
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

    if let Some(content_len) = resp.content_length()
        && content_len > MAX_RESPONSE_BYTES as u64
    {
        return Err(GeocodeError::non_retryable(
            "geocoder response exceeded 1 MiB limit",
        ));
    }

    let initial_cap = resp
        .content_length()
        .map_or(0, |len| (len as usize).min(MAX_RESPONSE_BYTES));
    let mut body = Vec::with_capacity(initial_cap);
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

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

#[derive(Default)]
struct LenientCow<'de>(Option<Cow<'de, str>>);

impl<'de> Deserialize<'de> for LenientCow<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientCowVisitor;

        impl<'de> Visitor<'de> for LenientCowVisitor {
            type Value = LenientCow<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value (string extracted)")
            }

            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(LenientCow(Some(Cow::Borrowed(v))))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientCow(Some(Cow::Owned(v.to_owned()))))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientCow(Some(Cow::Owned(v))))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientCow(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientCow(None))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientCow(None))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientCow(None))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientCow(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(LenientCow(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(LenientCow(None))
            }
        }

        deserializer.deserialize_any(LenientCowVisitor)
    }
}

struct LenientF64(Option<f64>);

impl<'de> Deserialize<'de> for LenientF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientF64Visitor;

        impl<'de> Visitor<'de> for LenientF64Visitor {
            type Value = LenientF64;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value (number extracted)")
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(LenientF64(Some(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LenientF64(Some(v as f64)))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientF64(Some(v as f64)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientF64(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientF64(None))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientF64(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(LenientF64(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(LenientF64(None))
            }
        }

        deserializer.deserialize_any(LenientF64Visitor)
    }
}

struct LenientExtent(Option<[f64; 4]>);

impl<'de> Deserialize<'de> for LenientExtent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientExtentVisitor;

        impl<'de> Visitor<'de> for LenientExtentVisitor {
            type Value = LenientExtent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value (4-number extent extracted)")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut arr = [0.0f64; 4];
                let mut count = 0usize;
                let mut all_valid = true;
                while let Some(elem) = seq.next_element::<LenientF64>()? {
                    if count < 4 {
                        if let Some(v) = elem.0 {
                            arr[count] = v;
                        } else {
                            all_valid = false;
                        }
                    }
                    count += 1;
                }
                Ok(LenientExtent((count == 4 && all_valid).then_some(arr)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientExtent(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(LenientExtent(None))
            }
        }

        deserializer.deserialize_any(LenientExtentVisitor)
    }
}

#[derive(Default)]
struct PhotonProperties<'de> {
    name: Option<Cow<'de, str>>,
    street: Option<Cow<'de, str>>,
    housenumber: Option<Cow<'de, str>>,
    locality: Option<Cow<'de, str>>,
    district: Option<Cow<'de, str>>,
    city: Option<Cow<'de, str>>,
    county: Option<Cow<'de, str>>,
    postcode: Option<Cow<'de, str>>,
    state: Option<Cow<'de, str>>,
    country: Option<Cow<'de, str>>,
    osm_type: Option<Cow<'de, str>>,
    osm_key: Option<Cow<'de, str>>,
    osm_value: Option<Cow<'de, str>>,
    extent: Option<[f64; 4]>,
}

impl<'de> Deserialize<'de> for PhotonProperties<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PhotonPropertiesVisitor;

        impl<'de> Visitor<'de> for PhotonPropertiesVisitor {
            type Value = PhotonProperties<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Photon properties object or any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut props = PhotonProperties::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "name" => props.name = map.next_value::<LenientCow<'de>>()?.0,
                        "street" => props.street = map.next_value::<LenientCow<'de>>()?.0,
                        "housenumber" => {
                            props.housenumber = map.next_value::<LenientCow<'de>>()?.0
                        }
                        "locality" => props.locality = map.next_value::<LenientCow<'de>>()?.0,
                        "district" => props.district = map.next_value::<LenientCow<'de>>()?.0,
                        "city" => props.city = map.next_value::<LenientCow<'de>>()?.0,
                        "county" => props.county = map.next_value::<LenientCow<'de>>()?.0,
                        "postcode" => props.postcode = map.next_value::<LenientCow<'de>>()?.0,
                        "state" => props.state = map.next_value::<LenientCow<'de>>()?.0,
                        "country" => props.country = map.next_value::<LenientCow<'de>>()?.0,
                        "osm_type" => props.osm_type = map.next_value::<LenientCow<'de>>()?.0,
                        "osm_key" => props.osm_key = map.next_value::<LenientCow<'de>>()?.0,
                        "osm_value" => props.osm_value = map.next_value::<LenientCow<'de>>()?.0,
                        "extent" => props.extent = map.next_value::<LenientExtent>()?.0,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(props)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(PhotonProperties::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(PhotonProperties::default())
            }
        }

        deserializer.deserialize_any(PhotonPropertiesVisitor)
    }
}

#[derive(Default, PartialEq, Eq)]
enum GeomType {
    #[default]
    PointOrUnknown,
    NotPoint,
}

impl<'de> Deserialize<'de> for GeomType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GeomTypeVisitor;

        impl<'de> Visitor<'de> for GeomTypeVisitor {
            type Value = GeomType;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("geometry type string or any JSON value")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(if v == "Point" {
                    GeomType::PointOrUnknown
                } else {
                    GeomType::NotPoint
                })
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(GeomType::PointOrUnknown)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(GeomType::PointOrUnknown)
            }
        }

        deserializer.deserialize_any(GeomTypeVisitor)
    }
}

#[derive(Default)]
struct CoordPair(Option<(f64, f64)>);

impl<'de> Deserialize<'de> for CoordPair {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CoordPairVisitor;

        impl<'de> Visitor<'de> for CoordPairVisitor {
            type Value = CoordPair;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("coordinate array or any JSON value")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<LenientF64>()?;
                let second = if first.is_some() {
                    seq.next_element::<LenientF64>()?
                } else {
                    None
                };
                drain_seq(seq)?;
                let pair = match (first, second) {
                    (Some(LenientF64(Some(lon))), Some(LenientF64(Some(lat)))) => Some((lon, lat)),
                    _ => None,
                };
                Ok(CoordPair(pair))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(CoordPair(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(CoordPair(None))
            }
        }

        deserializer.deserialize_any(CoordPairVisitor)
    }
}

struct PhotonGeometry {
    geom_type: GeomType,
    coordinates: Option<(f64, f64)>,
}

struct LenientGeometry(Option<PhotonGeometry>);

impl<'de> Deserialize<'de> for LenientGeometry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientGeometryVisitor;

        impl<'de> Visitor<'de> for LenientGeometryVisitor {
            type Value = LenientGeometry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("GeoJSON geometry object or any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut geom_type = GeomType::PointOrUnknown;
                let mut coordinates = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => geom_type = map.next_value::<GeomType>()?,
                        "coordinates" => coordinates = map.next_value::<CoordPair>()?.0,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LenientGeometry(Some(PhotonGeometry {
                    geom_type,
                    coordinates,
                })))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientGeometry(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(LenientGeometry(None))
            }
        }

        deserializer.deserialize_any(LenientGeometryVisitor)
    }
}

struct PhotonFeature<'de> {
    geometry: Option<PhotonGeometry>,
    properties: PhotonProperties<'de>,
}

struct LenientFeature<'de>(Option<PhotonFeature<'de>>);

impl<'de> Deserialize<'de> for LenientFeature<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientFeatureVisitor;

        impl<'de> Visitor<'de> for LenientFeatureVisitor {
            type Value = LenientFeature<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("GeoJSON feature object or any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut geometry = None;
                let mut properties = PhotonProperties::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "geometry" => geometry = map.next_value::<LenientGeometry>()?.0,
                        "properties" => properties = map.next_value::<PhotonProperties<'de>>()?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LenientFeature(Some(PhotonFeature {
                    geometry,
                    properties,
                })))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientFeature(None))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(LenientFeature(None))
            }
        }

        deserializer.deserialize_any(LenientFeatureVisitor)
    }
}

struct LenientFeatures<'de>(Vec<PhotonFeature<'de>>);

impl<'de> Deserialize<'de> for LenientFeatures<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientFeaturesVisitor;

        impl<'de> Visitor<'de> for LenientFeaturesVisitor {
            type Value = LenientFeatures<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("GeoJSON features array or any JSON value")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut features = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(16));
                while let Some(item) = seq.next_element::<LenientFeature<'de>>()? {
                    if let Some(f) = item.0 {
                        features.push(f);
                    }
                }
                Ok(LenientFeatures(features))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LenientFeatures(Vec::new()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                drain_map(map)?;
                Ok(LenientFeatures(Vec::new()))
            }
        }

        deserializer.deserialize_any(LenientFeaturesVisitor)
    }
}

struct PhotonResponse<'de> {
    features: Vec<PhotonFeature<'de>>,
}

impl<'de> Deserialize<'de> for PhotonResponse<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PhotonResponseVisitor;

        impl<'de> Visitor<'de> for PhotonResponseVisitor {
            type Value = PhotonResponse<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Photon FeatureCollection object or any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut features = Vec::new();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "features" {
                        features = map.next_value::<LenientFeatures<'de>>()?.0;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(PhotonResponse { features })
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq)?;
                Ok(PhotonResponse {
                    features: Vec::new(),
                })
            }
        }

        deserializer.deserialize_any(PhotonResponseVisitor)
    }
}

/// Parses a Photon GeoJSON response payload into at most `limit` geocoding hits.
///
/// This is the pure parser half of the Photon geocoder with no network I/O; malformed
/// features are skipped leniently and invalid JSON returns an error string.
pub fn parse_photon_hits(bytes: &[u8], limit: usize) -> Result<Vec<GeocodeHit>, String> {
    parse_photon_response(bytes, limit).map_err(|e| e.message)
}

fn parse_photon_response(bytes: &[u8], limit: usize) -> Result<Vec<GeocodeHit>, GeocodeError> {
    let parsed: PhotonResponse<'_> = serde_json::from_slice(bytes)
        .map_err(|e| GeocodeError::retryable(format!("invalid Photon JSON: {e}")))?;

    let mut hits = Vec::with_capacity(limit.min(parsed.features.len()));
    for feature in parsed.features {
        if hits.len() >= limit {
            break;
        }
        let Some(geom) = feature.geometry else {
            continue;
        };
        if geom.geom_type == GeomType::NotPoint {
            continue;
        }
        let Some((lon, lat)) = geom.coordinates else {
            continue;
        };
        if !is_valid_lon_lat(lon, lat) {
            continue;
        }
        let p = feature.properties;
        let name = build_photon_label(&p);
        let bbox = p
            .extent
            .and_then(|[a, b, c, d]| valid_bbox(a.min(c), b.min(d), a.max(c), b.max(d)));
        hits.push(GeocodeHit {
            name,
            lon,
            lat,
            district: p.district.map(Cow::into_owned),
            postcode: p.postcode.map(Cow::into_owned),
            city: p.city.map(Cow::into_owned),
            state: p.state.map(Cow::into_owned),
            country: p.country.map(Cow::into_owned),
            osm_type: p.osm_type.map(Cow::into_owned),
            osm_key: p.osm_key.map(Cow::into_owned),
            osm_value: p.osm_value.map(Cow::into_owned),
            bbox,
            in_installed_segments: None,
            distance_from_bias_km: None,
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

fn build_photon_label(p: &PhotonProperties<'_>) -> String {
    let mut parts: [&str; 9] = [""; 9];
    let mut count = 0usize;
    let addr_buf: Option<String>;

    if let Some(name) = p.name.as_deref()
        && !name.is_empty()
    {
        parts[count] = name;
        count += 1;
    }

    if let Some(street) = p.street.as_deref()
        && !street.is_empty()
    {
        let addr: &str = match p.housenumber.as_deref() {
            Some(nr) if !nr.is_empty() => {
                addr_buf = Some(format!("{street} {nr}"));
                addr_buf.as_deref().unwrap_or(street)
            }
            _ => street,
        };
        if !parts[..count].contains(&addr) {
            parts[count] = addr;
            count += 1;
        }
    }

    for opt in [
        p.locality.as_deref(),
        p.district.as_deref(),
        p.city.as_deref(),
        p.county.as_deref(),
        p.postcode.as_deref(),
        p.state.as_deref(),
        p.country.as_deref(),
    ] {
        if let Some(s) = opt
            && !s.is_empty()
            && !parts[..count].contains(&s)
        {
            parts[count] = s;
            count += 1;
        }
    }

    if count == 0 {
        return "Unnamed place".to_owned();
    }

    let total_len: usize = parts[..count].iter().map(|s| s.len()).sum::<usize>() + (count - 1) * 2;
    let mut out = String::with_capacity(total_len);
    for (idx, part) in parts[..count].iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(part);
    }
    out
}

#[derive(Debug, DeriveDeserialize)]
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

async fn query_nominatim(
    client: &Client,
    base_url: &str,
    query: &str,
    limit: usize,
    req: &GeocodeRequest,
    gate: &NominatimGate,
    ct: &CancellationToken,
) -> Result<Vec<GeocodeHit>, String> {
    gate.acquire(ct).await?;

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
            district: None,
            postcode: None,
            city: None,
            state: None,
            country: None,
            osm_type: place.osm_type,
            osm_key: place.category,
            osm_value: place.place_type,
            bbox,
            in_installed_segments: None,
            distance_from_bias_km: None,
        });
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_tag_rejects_degenerate_values() {
        for bad in [
            "",
            "a",
            "--",
            "-en",
            "en-",
            "en--US",
            "en_US",
            "a".repeat(17).as_str(),
        ] {
            assert!(
                !is_valid_lang_tag(bad),
                "expected lang={bad:?} to be rejected"
            );
        }
        for good in ["en", "de", "en-US", "zh-Hant"] {
            assert!(
                is_valid_lang_tag(good),
                "expected lang={good:?} to be accepted"
            );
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

    #[test]
    fn photon_parser_edge_cases_match_lenient_semantics() {
        // Non-object roots & missing/wrong-typed features -> empty Vec, no error
        for raw in ["null", "[]", "42", "\"hi\"", "{}", "{\"features\":null}", "{\"features\":{}}"]
        {
            let hits = parse_photon_response(raw.as_bytes(), 5).unwrap();
            assert!(hits.is_empty(), "expected empty hits for {raw}");
        }

        // Invalid JSON syntax -> retryable error
        let err = parse_photon_response(b"{not valid json", 5).unwrap_err();
        assert!(err.retryable);

        // Mixed features: non-object, missing/numeric type, 3D coords, integer coords,
        // wrong-typed fields, duplicate keys (last wins), escaped unicode, label dedup
        let raw = r#"{
            "type": "FeatureCollection",
            "features": [
                null,
                123,
                [],
                {
                    "geometry": { "type": "Polygon", "coordinates": [[[8.0, 50.0]]] },
                    "properties": { "name": "Skipped Poly" }
                },
                {
                    "geometry": { "type": 42, "coordinates": [8, 50, 125.0] },
                    "properties": {
                        "name": "First",
                        "name": "Frankfurt",
                        "street": "Neue Mainzer Stra\u00dfe",
                        "housenumber": 99,
                        "city": "Frankfurt",
                        "state": "Hesse",
                        "country": "Germany",
                        "extent": [8.6, 50.0, 8.7, 50.2, 99.0]
                    }
                },
                {
                    "geometry": { "coordinates": [8.68, 50.11] },
                    "properties": {
                        "name": "Gone",
                        "name": 42,
                        "street": "Mainzer Landstr",
                        "housenumber": "52"
                    }
                },
                {
                    "geometry": { "type": "Point", "coordinates": [8.69, 50.12] },
                    "properties": null
                },
                {
                    "geometry": { "type": "Point", "coordinates": [8.70] },
                    "properties": { "name": "Too Short" }
                },
                {
                    "geometry": { "type": "Point", "coordinates": ["8.70", "50.10"] },
                    "properties": { "name": "String Coords" }
                }
            ]
        }"#;

        let hits = parse_photon_response(raw.as_bytes(), 10).unwrap();
        assert_eq!(hits.len(), 3);
        // Feature 1: duplicate name last-wins, wrong-typed housenumber dropped, city deduped with name, 5-elem extent dropped
        assert_eq!(hits[0].lon, 8.0);
        assert_eq!(hits[0].lat, 50.0);
        assert_eq!(
            hits[0].name,
            "Frankfurt, Neue Mainzer Straße, Hesse, Germany"
        );
        assert!(hits[0].bbox.is_none());
        // Feature 2: name overwritten by 42 -> None, street + housenumber preserved
        assert_eq!(hits[1].name, "Mainzer Landstr 52");
        // Feature 3: null properties -> Unnamed place
        assert_eq!(hits[2].name, "Unnamed place");

        // limit == 0 returns empty
        assert!(parse_photon_response(raw.as_bytes(), 0).unwrap().is_empty());
    }

    #[test]
    fn geocode_cache_ttl_lru_and_key_normalization() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let base = StdInstant::now();
        let offset_ms = Arc::new(AtomicU64::new(0));
        let clock: ClockFn = {
            let offset_ms = Arc::clone(&offset_ms);
            Arc::new(move || base + Duration::from_millis(offset_ms.load(Ordering::SeqCst)))
        };
        let cache = GeocodeCache::with_clock(2, Duration::from_secs(60), clock);

        let req_a1 = GeocodeRequest {
            query: "  Frankfurt   am  Main ".to_owned(),
            limit: 0, // clamps to 1
            bias_lon: Some(-0.0),
            bias_lat: Some(50.11091),
            lang: Some("DE".to_owned()),
        };
        let req_a2 = GeocodeRequest {
            query: "frankfurt am main".to_owned(),
            limit: 1,
            bias_lon: Some(0.0),
            bias_lat: Some(50.11094),
            lang: Some("de".to_owned()),
        };
        let key_a1 = GeocodeCacheKey::from_validated(
            req_a1.query.trim(),
            req_a1.limit.clamp(1, 10),
            &req_a1,
            DEFAULT_PHOTON_URL,
            false,
        );
        let key_a2 = GeocodeCacheKey::from_validated(
            req_a2.query.trim(),
            req_a2.limit.clamp(1, 10),
            &req_a2,
            DEFAULT_PHOTON_URL,
            false,
        );
        assert_eq!(key_a1, key_a2);

        // Distinct fallback policy or limit must not collide
        let key_fallback = GeocodeCacheKey::from_validated(
            req_a2.query.trim(),
            1,
            &req_a2,
            DEFAULT_PHOTON_URL,
            true,
        );
        assert_ne!(key_a1, key_fallback);

        let key_b = GeocodeCacheKey::from_validated("berlin", 5, &req_a2, DEFAULT_PHOTON_URL, false);
        let key_c = GeocodeCacheKey::from_validated("munich", 5, &req_a2, DEFAULT_PHOTON_URL, false);

        let mk = |name: &str| CachedGeocode {
            provider: "photon",
            results: vec![GeocodeHit {
                name: name.to_owned(),
                lon: 8.68,
                lat: 50.11,
                district: None,
                postcode: None,
                city: None,
                state: None,
                country: None,
                osm_type: None,
                osm_key: None,
                osm_value: None,
                bbox: None,
                in_installed_segments: None,
                distance_from_bias_km: None,
            }],
        };

        let malformed = parse_photon_response(br#"{"error":"unavailable"}"#, 1).unwrap();
        cache.insert(key_a1.clone(), CachedGeocode {
            provider: "photon",
            results: malformed,
        });
        assert!(cache.get(&key_a1).is_none());
        cache.insert(key_a1.clone(), mk("A"));
        cache.insert(key_b.clone(), mk("B"));
        // Touch A so B becomes LRU
        let hit_a = cache.get(&key_a2).expect("A should hit via normalized key");
        assert_eq!(hit_a.into_response("frankfurt am main").query, "frankfurt am main");

        // Inserting C (capacity=2) must evict LRU (B), keeping A and C
        cache.insert(key_c.clone(), mk("C"));
        assert!(cache.get(&key_b).is_none(), "B should have been LRU-evicted");
        assert!(cache.get(&key_a1).is_some(), "A should remain");
        assert!(cache.get(&key_c).is_some(), "C should remain");

        // Advance clock to exact TTL boundary (60_000 ms): entries expire
        offset_ms.store(60_000, Ordering::SeqCst);
        assert!(cache.get(&key_a1).is_none(), "A should expire at TTL");
        assert!(cache.get(&key_c).is_none(), "C should expire at TTL");
    }

    #[tokio::test]
    async fn geocode_cache_honors_cancellation_before_returning_hit() {
        let cache = GeocodeCache::new();
        let req = GeocodeRequest {
            query: "Frankfurt".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let key = GeocodeCacheKey::from_validated("Frankfurt", 1, &req, DEFAULT_PHOTON_URL, false);
        cache.insert(
            key,
            CachedGeocode {
                provider: "photon",
                results: parse_photon_response(
                    br#"{"features":[{"geometry":{"type":"Point","coordinates":[8.68,50.11]},"properties":{"name":"Frankfurt"}}]}"#,
                    1,
                ).unwrap(),
            },
        );
        assert_eq!(cache.inner.lock().unwrap().map.len(), 1);
        let ct = CancellationToken::new();
        ct.cancel();
        let client = build_geocode_client().unwrap();
        let err = run_geocode_endpoints(
            &client,
            &req,
            "Frankfurt",
            1,
            DEFAULT_PHOTON_URL,
            false,
            Some(&cache),
            None,
            DEFAULT_NOMINATIM_URL,
            global_nominatim_gate(),
            &ct,
        )
        .await
        .expect_err("cancelled request must not return cached hit");
        assert_eq!(err, "operation cancelled");
    }

    #[tokio::test]
    async fn nominatim_gate_enforces_spacing_and_ignores_cancelled_waiters() {
        assert_eq!(NOMINATIM_MIN_INTERVAL, Duration::from_millis(1100));

        // Deterministic synchronous check on exact 1100ms interval
        let sync_gate = NominatimGate::new(NOMINATIM_MIN_INTERVAL);
        let t0 = Instant::now();
        assert!(sync_gate.try_acquire(t0).is_ok());
        assert_eq!(
            sync_gate.try_acquire(t0 + Duration::from_millis(500)),
            Err(t0 + Duration::from_millis(1100))
        );
        assert!(sync_gate.try_acquire(t0 + Duration::from_millis(1100)).is_ok());

        // Concurrent async spacing test with short interval (60ms) so test runs fast
        let interval = Duration::from_millis(60);
        let gate = Arc::new(NominatimGate::new(interval));
        let grants = Arc::new(StdMutex::new(Vec::<Instant>::new()));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let g = Arc::clone(&gate);
            let out = Arc::clone(&grants);
            handles.push(tokio::spawn(async move {
                g.acquire(&CancellationToken::new()).await.unwrap();
                out.lock().unwrap().push(Instant::now());
            }));
        }
        // Also spawn a waiter that cancels immediately while sleeping; must not block others
        let cancel_ct = CancellationToken::new();
        let g_cancel = Arc::clone(&gate);
        let ct_clone = cancel_ct.clone();
        let cancelled_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            g_cancel.acquire(&ct_clone).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_ct.cancel();
        let _ = cancelled_task.await;

        for h in handles {
            h.await.unwrap();
        }
        let mut times = grants.lock().unwrap().clone();
        times.sort();
        assert_eq!(times.len(), 4);
        for pair in times.windows(2) {
            let gap = pair[1].saturating_duration_since(pair[0]);
            assert!(
                gap >= interval.saturating_sub(Duration::from_millis(2)),
                "adjacent Nominatim grants too close: {gap:?} < {interval:?}"
            );
        }
    }

    #[tokio::test]
    async fn nominatim_fallback_releases_photon_permits_during_wait() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Mock Photon: returns 500 for q=fail and 200 OK for q=ok
        let photon_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let photon_addr = photon_listener.local_addr().unwrap();
        let photon_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = photon_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    if req_str.contains("q=fail") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    } else {
                        let body = r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[8.68,50.11]},"properties":{"name":"Photon OK"}}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        // Mock Nominatim: signals arrival and waits until released
        let nom_arrived = Arc::new(tokio::sync::Notify::new());
        let nom_release = Arc::new(tokio::sync::Notify::new());
        let nom_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nom_addr = nom_listener.local_addr().unwrap();
        let nom_arrived_srv = Arc::clone(&nom_arrived);
        let nom_release_srv = Arc::clone(&nom_release);
        let nom_srv = tokio::spawn(async move {
            let (mut sock, _) = nom_listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            nom_arrived_srv.notify_one();
            nom_release_srv.notified().await;
            let body = r#"[{"display_name":"Nominatim OK","lon":"8.68","lat":"50.11"}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        // Single Photon permit: if fallback leaked it, the second Photon call would deadlock!
        let permits = Arc::new(Semaphore::new(1));
        let cache = Arc::new(GeocodeCache::new());
        let nom_gate = Arc::new(NominatimGate::new(Duration::from_millis(10)));
        let client = build_geocode_client().unwrap();
        let photon_url = format!("http://{photon_addr}/api");
        let nom_url = format!("http://{nom_addr}/search");

        let c1 = client.clone();
        let p1 = Arc::clone(&permits);
        let cache1 = Arc::clone(&cache);
        let g1 = Arc::clone(&nom_gate);
        let pu1 = photon_url.clone();
        let nu1 = nom_url.clone();
        let fallback_task = tokio::spawn(async move {
            let req = GeocodeRequest {
                query: "fail".to_owned(),
                limit: 1,
                bias_lon: None,
                bias_lat: None,
                lang: None,
            };
            run_geocode_endpoints(
                &c1,
                &req,
                "fail",
                1,
                &pu1,
                true,
                Some(&cache1),
                Some((&p1, Instant::now() + Duration::from_secs(5), 5)),
                &nu1,
                &g1,
                &CancellationToken::new(),
            )
            .await
        });

        // Wait until fallback_task is parked inside Nominatim
        tokio::time::timeout(Duration::from_secs(2), nom_arrived.notified())
            .await
            .expect("fallback reached Nominatim");

        // Photon permit MUST already be free!
        assert_eq!(permits.available_permits(), 1);
        let ok_req = GeocodeRequest {
            query: "ok".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let ok_resp = tokio::time::timeout(
            Duration::from_secs(2),
            run_geocode_endpoints(
                &client,
                &ok_req,
                "ok",
                1,
                &photon_url,
                false,
                Some(&cache),
                Some((&permits, Instant::now() + Duration::from_secs(5), 5)),
                &nom_url,
                &nom_gate,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("Photon call should not be blocked by Nominatim fallback")
        .unwrap();
        assert_eq!(ok_resp.provider, "photon");
        assert_eq!(ok_resp.results[0].name, "Photon OK");

        // Release Nominatim and verify fallback completes cleanly
        nom_release.notify_one();
        let fb_resp = fallback_task.await.unwrap().unwrap();
        assert_eq!(fb_resp.provider, "nominatim");
        assert_eq!(fb_resp.results[0].name, "Nominatim OK");

        photon_srv.abort();
        let _ = nom_srv.await;
    }

    #[tokio::test]
    async fn fetch_bounded_bytes_rejects_oversized_content_length_upfront() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            // Advertise 2 MiB via Content-Length without sending the body
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2097152\r\n\r\n")
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let client = build_geocode_client().unwrap();
        let err = fetch_bounded_bytes(
            client.get(format!("http://{addr}/big")),
            &CancellationToken::new(),
        )
        .await
        .expect_err("Content-Length > 1 MiB must be rejected immediately");
        assert!(!err.retryable);
        assert!(err.message.contains("1 MiB"), "got: {}", err.message);
        server.abort();
    }

    #[test]
    fn photon_parser_extracts_disambiguation_fields_and_deduplicates_label() {
        let payload = serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [8.68, 50.11] },
                "properties": {
                    "name": "Römer",
                    "locality": "Altstadt",
                    "district": "Innenstadt I",
                    "city": "Frankfurt",
                    "county": "Frankfurt",
                    "postcode": "60311",
                    "state": "Hesse",
                    "country": "Germany"
                }
            }, {
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [8.69, 50.12] },
                "properties": {
                    "name": "Bad Types",
                    "district": 123,
                    "postcode": ["60311"]
                }
            }]
        });
        let bytes = serde_json::to_vec(&payload).unwrap();
        let hits = parse_photon_response(&bytes, 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].district.as_deref(), Some("Innenstadt I"));
        assert_eq!(hits[0].postcode.as_deref(), Some("60311"));
        assert_eq!(
            hits[0].name,
            "Römer, Altstadt, Innenstadt I, Frankfurt, 60311, Hesse, Germany"
        );
        assert!(hits[1].district.is_none());
        assert!(hits[1].postcode.is_none());
        assert_eq!(hits[1].name, "Bad Types");
    }

    #[tokio::test]
    async fn empty_and_malformed_photon_200_falls_back_to_nominatim_without_caching_empty() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let photon_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let photon_addr = photon_listener.local_addr().unwrap();
        let photon_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = photon_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = if req_str.contains("q=malformed") {
                        r#"{"error":"unavailable"}"#
                    } else {
                        r#"{"type":"FeatureCollection","features":[]}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let nom_calls = Arc::new(AtomicUsize::new(0));
        let nom_calls_srv = Arc::clone(&nom_calls);
        let nom_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nom_addr = nom_listener.local_addr().unwrap();
        let nom_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = nom_listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&nom_calls_srv);
                tokio::spawn(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = if req_str.contains("q=nowhere") {
                        r#"[]"#
                    } else {
                        r#"[{"display_name":"Fallback Hit","lon":"8.68","lat":"50.11"}]"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cache = Arc::new(GeocodeCache::new());
        let gate = Arc::new(NominatimGate::new(Duration::from_millis(1)));
        let client = build_geocode_client().unwrap();
        let photon_url = format!("http://{photon_addr}/api");
        let nom_url = format!("http://{nom_addr}/search");

        // 1. Empty 200 OK from Photon with can_fallback=false does NOT call Nominatim
        let req_empty = GeocodeRequest {
            query: "empty".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let res = run_geocode_endpoints(
            &client,
            &req_empty,
            "empty",
            1,
            &photon_url,
            false,
            Some(&cache),
            None,
            &nom_url,
            &gate,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.provider, "photon");
        assert!(res.results.is_empty());
        assert_eq!(nom_calls.load(Ordering::SeqCst), 0);

        // 2. Empty 200 OK from Photon with can_fallback=true falls back to Nominatim
        let res = run_geocode_endpoints(
            &client,
            &req_empty,
            "empty",
            1,
            &photon_url,
            true,
            Some(&cache),
            None,
            &nom_url,
            &gate,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.provider, "nominatim");
        assert_eq!(res.results[0].name, "Fallback Hit");
        assert_eq!(nom_calls.load(Ordering::SeqCst), 1);

        // 3. Malformed 200 OK from Photon (`{"error":"unavailable"}`) falls back to Nominatim
        let req_malformed = GeocodeRequest {
            query: "malformed".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let res = run_geocode_endpoints(
            &client,
            &req_malformed,
            "malformed",
            1,
            &photon_url,
            true,
            Some(&cache),
            None,
            &nom_url,
            &gate,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.provider, "nominatim");
        assert_eq!(res.results[0].name, "Fallback Hit");
        assert_eq!(nom_calls.load(Ordering::SeqCst), 2);

        // 4. Empty result from BOTH providers is NEVER cached
        let req_nowhere = GeocodeRequest {
            query: "nowhere".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let res1 = run_geocode_endpoints(
            &client,
            &req_nowhere,
            "nowhere",
            1,
            &photon_url,
            true,
            Some(&cache),
            None,
            &nom_url,
            &gate,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(res1.results.is_empty());
        assert_eq!(nom_calls.load(Ordering::SeqCst), 3);

        let res2 = run_geocode_endpoints(
            &client,
            &req_nowhere,
            "nowhere",
            1,
            &photon_url,
            true,
            Some(&cache),
            None,
            &nom_url,
            &gate,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(res2.results.is_empty());
        assert_eq!(
            nom_calls.load(Ordering::SeqCst),
            4,
            "empty Nominatim fallback result must not be cached"
        );

        photon_srv.abort();
        nom_srv.abort();
    }

    #[tokio::test]
    async fn empty_photon_200_with_failing_nominatim_returns_empty_ok() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let photon_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let photon_addr = photon_listener.local_addr().unwrap();
        let photon_srv = tokio::spawn(async move {
            let (mut sock, _) = photon_listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"type":"FeatureCollection","features":[]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let nom_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nom_addr = nom_listener.local_addr().unwrap();
        let nom_srv = tokio::spawn(async move {
            let (mut sock, _) = nom_listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
        });

        let cache = Arc::new(GeocodeCache::new());
        let gate = Arc::new(NominatimGate::new(Duration::from_millis(1)));
        let client = build_geocode_client().unwrap();
        let req = GeocodeRequest {
            query: "nothinghere".to_owned(),
            limit: 1,
            bias_lon: None,
            bias_lat: None,
            lang: None,
        };
        let res = run_geocode_endpoints(
            &client,
            &req,
            "nothinghere",
            1,
            &format!("http://{photon_addr}/api"),
            true,
            Some(&cache),
            None,
            &format!("http://{nom_addr}/search"),
            &gate,
            &CancellationToken::new(),
        )
        .await
        .expect("empty Photon + failing Nominatim should return empty Ok");
        assert_eq!(res.provider, "photon");
        assert!(res.results.is_empty());

        photon_srv.abort();
        nom_srv.abort();
    }
}

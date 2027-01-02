//! Axum HTTP router implementing upstream `/brouter`, `/brouter/profile`,
//! plus `/api/profiles`, `/api/segments`, and optional static UI serving.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING,
    CONTENT_LENGTH, CONTENT_TYPE, REFERRER_POLICY, RETRY_AFTER, VARY, WWW_AUTHENTICATE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use brouter_core::RoutingError;
use brouter_mapaccess::{MapAccessError, SegmentBounds, SegmentSource};
use brouter_mcp::{
    BrouterMcpServer, McpConfig, StreamableHttpServerConfig, streamable_http_service,
};
use brouter_service::{
    JobClass, JobError, ProfileRepository, ProfileStore, ProfileStoreError, RouteError,
    RouteService, WorkerPool, classify_route_request,
};
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::docs::API_DOCS_HTML;
use crate::params::{parse_route_params, try_parse_form_urlencoded_into};

/// Embedded OpenAPI 3.1 YAML specification served at `GET /api/openapi.yaml`.
pub const OPENAPI_YAML: &str = include_str!("../../../docs/openapi.yaml");

/// Configuration for the embedded Streamable HTTP `/mcp` endpoint on `brouter serve`.
#[derive(Debug, Clone)]
pub struct McpHttpConfig {
    /// Allowed `Host` header values for DNS-rebinding protection (defaults to loopback hosts).
    pub allowed_hosts: Vec<String>,
    /// Allowed browser `Origin` patterns for CSRF/cross-origin protection (defaults to loopback).
    pub allowed_origins: Vec<String>,
    /// Optional Bearer token required in `Authorization: Bearer <token>` on `/mcp`.
    pub bearer_token: Option<String>,
    /// Optional base URL of the running Web UI for route permalinks.
    pub ui_base_url: Option<String>,
    /// Optional directory where `export_route_gpx` may save GPX files.
    pub export_dir: Option<PathBuf>,
    /// Disables external network tools (`geocode`) when `true`.
    pub offline: bool,
    /// Optional override URL for Photon geocoding (primarily for self-hosted Photon or tests).
    pub geocode_base_url: Option<String>,
    /// Opt-in flag enabling rate-limited public Nominatim fallback when Photon fails.
    pub allow_nominatim_fallback: bool,
    /// When `true`, disables in-memory legacy sessions and prefers single-shot JSON responses
    /// (`legacy_session_mode = false`, `json_response = true`), suitable for serverless / multi-instance deployments.
    pub stateless: bool,
    /// Shutdown cancellation token terminating active and pre-session MCP HTTP requests.
    pub cancellation_token: CancellationToken,
}

impl Default for McpHttpConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: vec!["localhost".into(), "127.0.0.1".into(), "::1".into()],
            allowed_origins: vec![
                "http://localhost:*".into(),
                "http://127.0.0.1:*".into(),
                "http://[::1]:*".into(),
            ],
            bearer_token: None,
            ui_base_url: None,
            export_dir: None,
            offline: false,
            geocode_base_url: None,
            allow_nominatim_fallback: false,
            stateless: false,
            cancellation_token: CancellationToken::new(),
        }
    }
}

/// Checks whether an inbound `Origin` header matches an allowed origin pattern
/// (`"http://localhost:*"` or exact `"https://app.example.com"`).
fn origin_matches_allowlist(origin: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|pattern| {
        if let Some(prefix) = pattern.strip_suffix(":*") {
            if origin == prefix {
                return true;
            }
            if let Some(port) = origin
                .strip_prefix(prefix)
                .and_then(|r| r.strip_prefix(':'))
            {
                return !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
            }
            false
        } else {
            origin == pattern
        }
    })
}

/// Constant-time byte comparison for bearer token verification.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const MAX_MCP_BODY_BYTES: usize = 1_000_000;

/// Case-insensitive RFC 6750 `Bearer <token>` prefix parser.
fn strip_bearer_prefix(header: &str) -> Option<&str> {
    let (scheme, rest) = header.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(rest)
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("strict-origin-when-cross-origin"));
    resp
}

fn static_asset_cache_control(path: &str) -> &'static str {
    if path == "/" || path == "/index.html" || path == "/map.js" {
        return "no-cache";
    }
    if (path.starts_with("/brouter-ui-") && (path.ends_with(".wasm") || path.ends_with(".js")))
        || (path.starts_with("/style-") && path.ends_with(".css"))
    {
        return "public, max-age=31536000, immutable";
    }
    if path.starts_with("/vendor/") {
        return "public, max-age=86400, stale-while-revalidate=604800";
    }
    if path.starts_with("/assets/") {
        return "public, max-age=604800";
    }
    "public, max-age=3600"
}

async fn static_cache_control_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let mut resp = next.run(req).await;
    if resp.status().is_success() || resp.status() == StatusCode::NOT_MODIFIED {
        let headers = resp.headers_mut();
        headers
            .entry(CACHE_CONTROL)
            .or_insert_with(|| HeaderValue::from_static(static_asset_cache_control(&path)));
        // `ServeDir::precompressed_gzip()` / `CompressionLayer` may serve a gzip-encoded
        // representation; ensure shared caches never serve it to clients without gzip.
        let has_vary_accept_encoding = headers.get_all(VARY).iter().any(|value| {
            value.to_str().is_ok_and(|raw| {
                raw.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("accept-encoding"))
            })
        });
        if !has_vary_accept_encoding {
            headers.append(VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
    resp
}

/// Only compress JSON responses on `/mcp`; plain-text errors and SSE streams stay untouched.
fn is_json_response(
    _status: StatusCode,
    _version: axum::http::Version,
    headers: &HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"))
}

/// Checks whether the client's `Accept-Encoding` header permits `gzip` (respecting `q=0`).
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut wildcard_allowed = false;
    let mut explicit_gzip: Option<bool> = None;

    for val in headers.get_all(ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';').map(str::trim);
            let Some(coding) = parts.next() else {
                continue;
            };
            let mut q: f32 = 1.0;
            for param in parts {
                if let Some(q_val) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    && let Ok(parsed) = q_val.trim().parse::<f32>()
                {
                    q = parsed;
                }
            }
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                explicit_gzip = Some(q > 0.0);
            } else if coding == "*" {
                wildcard_allowed = q > 0.0;
            }
        }
    }

    explicit_gzip.unwrap_or(wildcard_allowed)
}

fn gzip_static_bytes(raw: &[u8]) -> Bytes {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    let _ = encoder.write_all(raw);
    Bytes::from(encoder.finish().unwrap_or_default())
}

fn openapi_yaml_gzip() -> &'static Bytes {
    static CACHE: OnceLock<Bytes> = OnceLock::new();
    CACHE.get_or_init(|| gzip_static_bytes(OPENAPI_YAML.as_bytes()))
}

fn api_docs_html_gzip() -> &'static Bytes {
    static CACHE: OnceLock<Bytes> = OnceLock::new();
    CACHE.get_or_init(|| gzip_static_bytes(API_DOCS_HTML.as_bytes()))
}

#[derive(Clone)]
struct McpGuardState {
    bearer_token: Option<Arc<String>>,
    shutdown_ct: CancellationToken,
}

fn is_length_limit_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.to_string()
            .to_ascii_lowercase()
            .contains("length limit exceeded")
        {
            return true;
        }
        cur = e.source();
    }
    false
}

async fn mcp_guard_middleware(
    State(guard): State<McpGuardState>,
    req: Request,
    next: Next,
) -> Response {
    if guard.shutdown_ct.is_cancelled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(RETRY_AFTER, "5")],
            "server shutting down\n",
        )
            .into_response();
    }
    // Allow CORS preflight OPTIONS without auth; enforce Bearer auth on actual MCP calls
    if req.method() != Method::OPTIONS
        && let Some(expected) = &guard.bearer_token
    {
        let provided = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(strip_bearer_prefix);
        let ok = provided.is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()));
        if !ok {
            return (
                StatusCode::UNAUTHORIZED,
                [(WWW_AUTHENTICATE, "Bearer")],
                "Unauthorized\n",
            )
                .into_response();
        }
    }

    // Reject oversized MCP request bodies before passing to the raw StreamableHttpService
    if let Some(len) = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && len > MAX_MCP_BODY_BYTES
    {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "MCP request body too large\n",
        )
            .into_response();
    }
    let req = if req.method() == Method::POST {
        let (parts, body) = req.into_parts();
        let bytes = tokio::select! {
            biased;
            () = guard.shutdown_ct.cancelled() => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(RETRY_AFTER, "5")],
                    "server shutting down\n",
                )
                    .into_response();
            }
            res = axum::body::to_bytes(body, MAX_MCP_BODY_BYTES) => match res {
                Ok(bytes) => bytes,
                Err(err) if is_length_limit_error(&err) => {
                    return (StatusCode::PAYLOAD_TOO_LARGE, "MCP request body too large\n")
                        .into_response();
                }
                Err(_) => {
                    return (StatusCode::BAD_REQUEST, "failed reading MCP request body\n")
                        .into_response();
                }
            },
        };
        Request::from_parts(parts, Body::from(bytes))
    } else {
        req
    };

    tokio::select! {
        biased;
        () = guard.shutdown_ct.cancelled() => {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(RETRY_AFTER, "5")],
                "server shutting down\n",
            )
                .into_response()
        }
        resp = next.run(req) => resp,
    }
}

/// Shared server state passed to Axum handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    pub segments: Arc<dyn SegmentSource>,
    pub profiles: Arc<ProfileStore>,
    pub concurrency: Arc<Semaphore>,
    /// Total per-request budget, covering both the wait for a worker and its execution.
    pub max_running_time: Duration,
    /// Finished-route cache budget in bytes (`0` disables caching).
    pub route_cache_bytes: usize,
    pub use_rfc_mime_type: bool,
    pub ui_dist_dir: Option<PathBuf>,
    pub mcp: Option<McpHttpConfig>,
}

/// Optional server behavior toggles supplied to [`build_router_with_options`].
#[derive(Debug, Clone, Default)]
pub struct RouterOptions {
    /// When `true`, successful `/brouter` responses include an opt-in standard
    /// `Server-Timing` header (`parse`, `queue`, `profile`, `route`, `total`) and CORS
    /// exposes it to browsers.
    pub timing_headers: bool,
    /// Extra permits reserved for cheap jobs classified by `brouter_service`. `None`
    /// defaults to one permit per non-empty pool (0 disables the express lane).
    pub express_permits: Option<usize>,
}

#[derive(Debug, Clone)]
struct RouterState {
    app: AppState,
    routes: RouteService,
    options: RouterOptions,
    segments_json_cache: Arc<RwLock<Option<(u64, Bytes)>>>,
}

const SERVER_TIMING_HEADER: HeaderName = HeaderName::from_static("server-timing");

/// `GET /api/segments` entry.
#[derive(Debug, Serialize)]
struct SegmentJson<'a> {
    name: &'a str,
    min_lon: i32,
    min_lat: i32,
    max_lon: i32,
    max_lat: i32,
    size_bytes: u64,
}

impl<'a> From<&'a SegmentBounds> for SegmentJson<'a> {
    fn from(b: &'a SegmentBounds) -> Self {
        Self {
            name: &b.name,
            min_lon: b.lon_min,
            min_lat: b.lat_min,
            max_lon: b.lon_max,
            max_lat: b.lat_max,
            size_bytes: b.size_bytes,
        }
    }
}

/// Build-time version metadata exposed by `GET /api/version`.
pub const BUILD_VERSION: &str = env!("BROUTER_BUILD_VERSION");
/// Short git commit SHA injected at build time (empty if unavailable).
pub const BUILD_GIT_SHA: &str = env!("BROUTER_BUILD_GIT_SHA");
/// Exact git release tag (e.g. `v0.4.0`) when built from a release tag (empty otherwise).
pub const BUILD_RELEASE_TAG: &str = env!("BROUTER_BUILD_RELEASE_TAG");

#[derive(Debug, Serialize)]
struct VersionInfoJson {
    name: &'static str,
    version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_sha: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_tag: Option<&'static str>,
}

fn current_version_info() -> VersionInfoJson {
    VersionInfoJson {
        name: "brouter-server",
        version: BUILD_VERSION,
        git_sha: (!BUILD_GIT_SHA.is_empty()).then_some(BUILD_GIT_SHA),
        release_tag: (!BUILD_RELEASE_TAG.is_empty()).then_some(BUILD_RELEASE_TAG),
    }
}

/// Builds the complete Axum router with CORS, gzip compression, optional `/mcp`, `/api/docs`, and optional static UI.
pub fn build_router(state: AppState) -> Router {
    build_router_with_options(state, RouterOptions::default())
}

/// Builds the complete Axum router with optional behavior toggles such as `Server-Timing` headers.
pub fn build_router_with_options(state: AppState, options: RouterOptions) -> Router {
    let ui_dir = state.ui_dist_dir.clone();
    let mcp_cfg = state.mcp.clone();
    let express_permits = options
        .express_permits
        .unwrap_or_else(|| if state.concurrency.available_permits() > 0 { 1 } else { 0 });
    let routes = RouteService::new(
        Arc::clone(&state.segments),
        Arc::clone(&state.profiles) as Arc<dyn ProfileRepository>,
        WorkerPool::from_semaphore_with_express(Arc::clone(&state.concurrency), express_permits),
        state.max_running_time,
    )
    .with_route_cache_bytes(state.route_cache_bytes);
    let timing_headers = options.timing_headers;

    let router_state = RouterState {
        app: state,
        routes: routes.clone(),
        options,
        segments_json_cache: Arc::new(RwLock::new(None)),
    };

    let mut api = Router::new()
        .route(
            "/brouter",
            get(handle_route_get)
                .post(handle_route_body)
                .put(handle_route_body)
                .layer(DefaultBodyLimit::max(1_000_000)),
        )
        .route(
            "/brouter/profile",
            post(handle_profile_upload_new).layer(DefaultBodyLimit::max(512 * 1024)),
        )
        .route(
            "/brouter/profile/{id}",
            post(handle_profile_upload_id).layer(DefaultBodyLimit::max(512 * 1024)),
        )
        .route("/api/profiles", get(handle_list_profiles))
        .route("/api/profiles/{name}", get(handle_get_profile_source))
        .route("/api/segments", get(handle_list_segments))
        .route("/api/version", get(handle_version))
        .route("/api/openapi.yaml", get(handle_openapi_yaml))
        .route("/api/docs", get(handle_api_docs))
        .route("/robots.txt", get(handle_robots))
        .with_state(router_state);

    if let Some(dir) = ui_dir {
        let static_ui = Router::new()
            .fallback_service(
                ServeDir::new(dir)
                    .append_index_html_on_directories(true)
                    .precompressed_gzip(),
            )
            .layer(middleware::from_fn(static_cache_control_middleware));
        api = api.fallback_service(static_ui);
    }

    // Apply fast gzip compression and permissive CORS ONLY to standard API/static routes
    let api_cors = if timing_headers {
        CorsLayer::permissive().expose_headers([SERVER_TIMING_HEADER])
    } else {
        CorsLayer::permissive()
    };
    let mut app = Router::new().merge(
        api.layer(CompressionLayer::new().quality(CompressionLevel::Fastest))
            .layer(api_cors),
    );

    if let Some(cfg) = mcp_cfg {
        let mcp_server = BrouterMcpServer::with_routes(
            routes,
            McpConfig {
                ui_base_url: cfg.ui_base_url,
                openapi_yaml: Some(OPENAPI_YAML.to_owned()),
                export_dir: cfg.export_dir,
                offline: cfg.offline,
                geocode_base_url: cfg.geocode_base_url,
                allow_nominatim_fallback: cfg.allow_nominatim_fallback,
                ..McpConfig::default()
            },
        );
        let mut http_cfg = StreamableHttpServerConfig::default();
        http_cfg.cancellation_token = cfg.cancellation_token.clone();
        if cfg.stateless {
            http_cfg.legacy_session_mode = false;
            http_cfg.json_response = true;
            http_cfg.sse_keep_alive = None;
        }
        if !cfg.allowed_hosts.is_empty() {
            http_cfg.allowed_hosts = cfg.allowed_hosts;
        }
        if cfg.allowed_origins.is_empty() {
            http_cfg = http_cfg.enforce_origin_validation();
        } else {
            http_cfg.allowed_origins = cfg.allowed_origins.clone();
        }
        let mcp_service = streamable_http_service(mcp_server, http_cfg);

        // Strictly scope CORS on `/mcp` to the same Origin allowlist enforced by rmcp
        let allowed_origins = Arc::new(cfg.allowed_origins);
        let mcp_cors = CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(move |origin, _parts| {
                origin
                    .to_str()
                    .is_ok_and(|o| origin_matches_allowlist(o, &allowed_origins))
            }))
            .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
            .allow_headers([
                CONTENT_TYPE,
                ACCEPT,
                AUTHORIZATION,
                HeaderName::from_static("mcp-session-id"),
                HeaderName::from_static("mcp-protocol-version"),
                HeaderName::from_static("last-event-id"),
            ])
            .expose_headers([HeaderName::from_static("mcp-session-id")]);

        let guard_state = McpGuardState {
            bearer_token: cfg.bearer_token.map(Arc::new),
            shutdown_ct: cfg.cancellation_token,
        };
        let mcp_router = Router::new()
            .nest_service("/mcp", mcp_service)
            // Compress single-shot JSON answers; the default predicate skips SSE and tiny bodies.
            .layer(
                CompressionLayer::new()
                    .quality(CompressionLevel::Fastest)
                    .compress_when(DefaultPredicate::new().and(is_json_response)),
            )
            .layer(middleware::from_fn_with_state(
                guard_state,
                mcp_guard_middleware,
            ))
            .layer(mcp_cors);

        app = app.merge(mcp_router);
    }

    app.layer(middleware::from_fn(security_headers_middleware))
        .layer(TraceLayer::new_for_http())
}

async fn handle_version() -> Response {
    (
        StatusCode::OK,
        [(CACHE_CONTROL, "no-cache")],
        axum::Json(current_version_info()),
    )
        .into_response()
}

async fn handle_openapi_yaml(headers: HeaderMap) -> Response {
    if accepts_gzip(&headers) {
        return (
            StatusCode::OK,
            [
                (CONTENT_TYPE, "application/yaml; charset=utf-8"),
                (CONTENT_ENCODING, "gzip"),
                (CACHE_CONTROL, "public, max-age=300"),
                (VARY, "Accept-Encoding"),
            ],
            openapi_yaml_gzip().clone(),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/yaml; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=300"),
            (VARY, "Accept-Encoding"),
        ],
        OPENAPI_YAML,
    )
        .into_response()
}

async fn handle_api_docs(headers: HeaderMap) -> Response {
    if accepts_gzip(&headers) {
        return (
            StatusCode::OK,
            [
                (CONTENT_TYPE, "text/html; charset=utf-8"),
                (CONTENT_ENCODING, "gzip"),
                (CACHE_CONTROL, "public, max-age=300"),
                (VARY, "Accept-Encoding"),
            ],
            api_docs_html_gzip().clone(),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=300"),
            (VARY, "Accept-Encoding"),
        ],
        API_DOCS_HTML,
    )
        .into_response()
}

async fn handle_robots() -> &'static str {
    "User-agent: *\nDisallow: /\n"
}

async fn handle_route_get(
    State(state): State<RouterState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    execute_route(state, query).await
}

async fn handle_route_body(
    State(state): State<RouterState>,
    Query(mut query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let text = String::from_utf8_lossy(&body);
    if let Err(e) = try_parse_form_urlencoded_into(&text, &mut query) {
        tracing::warn!(error = %e, "invalid /brouter form body");
        return (StatusCode::BAD_REQUEST, format!("{e}\n")).into_response();
    }
    execute_route(state, query).await
}

async fn execute_route(state: RouterState, raw_params: HashMap<String, String>) -> Response {
    let started = Instant::now();
    let parsed = match parse_route_params(&raw_params) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "invalid /brouter request");
            return (StatusCode::BAD_REQUEST, format!("{e}\n")).into_response();
        }
    };
    let parse_time = started.elapsed();
    let profile = parsed.profile;
    let explicit_format = parsed.explicit_format;
    let waypoints = parsed.request.waypoints.len();
    let nogos = parsed.request.nogos.len();
    let alt = parsed.request.alternative_idx;

    let routes = state.routes.clone();
    let job_profile = profile.clone();
    let overrides = parsed.profile_overrides;
    // A preview runs next to its full route. It must not take a worker others are waiting for,
    // nor the one kept free for short routes.
    let is_preview = raw_params.get("preview").is_some_and(|v| v == "1");
    let class = if is_preview {
        JobClass::Normal
    } else {
        classify_route_request(&parsed.request)
    };
    let mut req = parsed.request;
    let lookup = tokio::time::timeout(
        state.app.max_running_time.saturating_sub(started.elapsed()),
        routes.lookup_route_cache(&job_profile, &overrides, &req),
    )
    .await;
    let result = match lookup {
        Err(_) => Err(JobError::DeadlineExceeded(state.app.max_running_time)),
        Ok(brouter_service::RouteCacheLookup::Hit(routed)) => Ok(Ok((routed, Duration::ZERO))),
        Ok(brouter_service::RouteCacheLookup::Miss(prepared)) => {
            let mut limits = state.routes.job_limits(started.elapsed());
            if is_preview {
                limits = limits.with_max_queue_wait(Duration::ZERO);
            }
            state
                .routes
                .workers()
                .run(class, limits, std::future::pending(), move |job| {
                    routes
                        .route_with_lookup(job, &job_profile, &overrides, &mut req, prepared)
                        .map(|routed| (routed, job.queue_time()))
                })
                .await
        }
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let (routed, queue_time) = match result {
        Ok(Ok(routed)) => routed,
        Ok(Err(e)) => {
            return route_error_response(&e, &profile, waypoints, nogos, elapsed_ms);
        }
        Err(e) => return job_error_response(&e, &profile, elapsed_ms),
    };

    let output = routed.output;
    tracing::info!(
        profile = %profile,
        waypoints,
        nogos,
        alt,
        dist_m = output.track.as_ref().map_or(0, |t| t.distance),
        elapsed_ms,
        "routed /brouter"
    );
    let mut headers = HeaderMap::new();
    let mime = match explicit_format {
        Some(_)
            if state.app.use_rfc_mime_type && output.mime_type == "application/vnd.geo+json" =>
        {
            "application/geo+json"
        }
        Some(_) => output.mime_type,
        None => "text/plain",
    };
    if let Ok(val) = HeaderValue::from_str(&format!("{mime}; charset=utf-8")) {
        headers.insert(CONTENT_TYPE, val);
    }
    if explicit_format.is_some()
        && let Ok(val) =
            HeaderValue::from_str(&format!("attachment; filename=\"{}\"", output.file_name))
    {
        headers.insert(CONTENT_DISPOSITION, val);
    }
    if state.options.timing_headers {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let timing = format!(
            "parse;dur={:.3}, queue;dur={:.3}, profile;dur={:.3}, route;dur={:.3}, total;dur={:.3}",
            ms(parse_time),
            ms(queue_time),
            ms(routed.profile_time),
            ms(routed.route_time),
            ms(started.elapsed()),
        );
        if let Ok(val) = HeaderValue::from_str(&timing) {
            headers.insert(SERVER_TIMING_HEADER, val);
        }
    }
    (StatusCode::OK, headers, output.formatted).into_response()
}

fn route_error_response(
    err: &RouteError,
    profile: &str,
    waypoints: usize,
    nogos: usize,
    elapsed_ms: u64,
) -> Response {
    let (status, body) = match err {
        RouteError::Profile(ProfileStoreError::NotFound(name)) => (
            StatusCode::BAD_REQUEST,
            format!("profile {name} not found\n"),
        ),
        RouteError::Profile(ProfileStoreError::Io(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal storage error\n".to_owned(),
        ),
        // The area is not covered by the installed maps, which is no fault of the server.
        RouteError::Routing(RoutingError::MapAccess(e @ MapAccessError::DatafileNotFound(_))) => {
            (StatusCode::BAD_REQUEST, format!("{e}\n"))
        }
        RouteError::Routing(RoutingError::MapAccess(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal map access error\n".to_owned(),
        ),
        RouteError::Routing(RoutingError::Cancelled) => (
            StatusCode::REQUEST_TIMEOUT,
            "routing cancelled\n".to_owned(),
        ),
        RouteError::Routing(RoutingError::Timeout(_)) => {
            (StatusCode::REQUEST_TIMEOUT, format!("{err}\n"))
        }
        other => (StatusCode::BAD_REQUEST, format!("{other}\n")),
    };
    if status.is_server_error() {
        tracing::error!(%profile, waypoints, nogos, error = %err, elapsed_ms, "routing failed");
    } else {
        tracing::warn!(%profile, waypoints, nogos, error = %err, elapsed_ms, "routing failed");
    }
    (status, body).into_response()
}

fn job_error_response(err: &JobError, profile: &str, elapsed_ms: u64) -> Response {
    let (status, body) = job_error_parts(err);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        tracing::error!(%profile, error = %err, elapsed_ms, "routing job failed");
    } else {
        tracing::warn!(%profile, error = %err, elapsed_ms, "routing job did not complete");
    }
    let mut resp = (status, format!("{body}\n")).into_response();
    if let Some(retry_after) = retry_after_secs(err) {
        resp.headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static(retry_after));
    }
    resp
}

fn retry_after_secs(err: &JobError) -> Option<&'static str> {
    match err {
        JobError::QueueTimeout(_) => Some("2"),
        JobError::ShuttingDown => Some("5"),
        JobError::Cancelled | JobError::DeadlineExceeded(_) | JobError::WorkerFailed(_) => None,
    }
}

fn job_error_parts(err: &JobError) -> (StatusCode, &'static str) {
    match err {
        JobError::ShuttingDown => (StatusCode::SERVICE_UNAVAILABLE, "server shutting down"),
        JobError::QueueTimeout(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "server busy, try again shortly",
        ),
        JobError::Cancelled => (StatusCode::REQUEST_TIMEOUT, "routing cancelled"),
        JobError::DeadlineExceeded(_) => (
            StatusCode::REQUEST_TIMEOUT,
            "operation killed by thread-priority-watchdog after timeout",
        ),
        JobError::WorkerFailed(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal routing task failure",
        ),
    }
}

async fn handle_profile_upload_new(State(state): State<RouterState>, body: Bytes) -> Response {
    upload_profile_inner(state, None, body).await
}

async fn handle_profile_upload_id(
    State(state): State<RouterState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    upload_profile_inner(state, Some(id), body).await
}

async fn upload_profile_inner(state: RouterState, id: Option<String>, body: Bytes) -> Response {
    const JSON_CT: [(HeaderName, &str); 1] = [(CONTENT_TYPE, "application/json; charset=utf-8")];
    let text = match std::str::from_utf8(&body) {
        Ok(s) => s.to_owned(),
        Err(_) => {
            let payload = serde_json::json!({ "error": "profile must be valid UTF-8" }).to_string();
            return (StatusCode::OK, JSON_CT, payload).into_response();
        }
    };
    let profiles = Arc::clone(&state.app.profiles);
    let res = state
        .routes
        .workers()
        .run(
            JobClass::Upload,
            state.routes.job_limits(Duration::ZERO),
            std::future::pending(),
            move |job| {
                profiles.upload_custom_with_hook(id.as_deref(), &text, || {
                    if job.gate().begin_commit() {
                        Ok(())
                    } else {
                        Err(ProfileStoreError::Cancelled)
                    }
                })
            },
        )
        .await;

    let error_json = |status: StatusCode, message: &str| {
        let payload = serde_json::json!({ "error": message }).to_string();
        (status, JSON_CT, payload).into_response()
    };
    match res {
        Ok(Ok((profile_id, _))) => {
            let payload = serde_json::json!({ "profileid": profile_id }).to_string();
            (StatusCode::OK, JSON_CT, payload).into_response()
        }
        Ok(Err(ProfileStoreError::Io(e))) => {
            tracing::error!(error = %e, "I/O error saving custom profile");
            error_json(StatusCode::INTERNAL_SERVER_ERROR, "internal storage error")
        }
        // Upstream BRouter reports compile errors as `200 {"error": ...}`.
        Ok(Err(e)) => error_json(StatusCode::OK, &e.to_string()),
        Err(JobError::WorkerFailed(e)) => {
            tracing::error!(error = %e, "profile upload worker failed");
            error_json(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }
        Err(e) => {
            let (status, message) = job_error_parts(&e);
            let mut resp = error_json(status, message);
            if let Some(retry_after) = retry_after_secs(&e) {
                resp.headers_mut()
                    .insert(RETRY_AFTER, HeaderValue::from_static(retry_after));
            }
            resp
        }
    }
}

async fn handle_list_profiles(State(state): State<RouterState>) -> Response {
    const JSON_CT: [(HeaderName, &str); 1] = [(CONTENT_TYPE, "application/json")];
    let profiles = Arc::clone(&state.app.profiles);
    match tokio::task::spawn_blocking(move || {
        // Metadata validation for the cached snapshot performs filesystem syscalls, so keep
        // it on the blocking pool rather than a Tokio reactor worker thread.
        profiles
            .try_cached_profiles_json()
            .map_or_else(|| profiles.list_profiles_json(), Ok)
    })
    .await
    {
        Ok(Ok(bytes)) => (StatusCode::OK, JSON_CT, bytes).into_response(),
        Ok(Err(ProfileStoreError::Io(e))) => {
            tracing::error!(error = %e, "I/O error listing profiles");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal storage error").into_response()
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "failed listing profiles");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "list_profiles task join failure");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

async fn handle_get_profile_source(
    State(state): State<RouterState>,
    Path(name): Path<String>,
) -> Response {
    let profiles = Arc::clone(&state.app.profiles);
    match tokio::task::spawn_blocking(move || profiles.read_source(&name)).await {
        Ok(Ok(src)) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            src,
        )
            .into_response(),
        Ok(Err(ProfileStoreError::NotFound(n))) => {
            (StatusCode::NOT_FOUND, format!("profile {n} not found")).into_response()
        }
        Ok(Err(ProfileStoreError::Io(e))) => {
            tracing::error!(error = %e, "I/O error reading profile source");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal storage error").into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "get_profile_source task join failure");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

async fn handle_list_segments(State(state): State<RouterState>) -> Response {
    const JSON_CT: [(HeaderName, &str); 1] = [(CONTENT_TYPE, "application/json")];
    let segments = Arc::clone(&state.app.segments);
    let json_cache = Arc::clone(&state.segments_json_cache);
    match tokio::task::spawn_blocking(move || {
        // Fast-path directory/file stamp validation runs on the blocking pool so large
        // segment directories never block a Tokio reactor thread.
        if let Some((_, rev)) = segments.try_list_segments_cached()
            && let Ok(guard) = json_cache.read()
            && let Some((cached_rev, bytes)) = guard.as_ref()
            && *cached_rev == rev
        {
            return bytes.clone();
        }
        let (list, rev) = segments.list_segments_cached();
        let json_list: Vec<SegmentJson> = list.iter().map(Into::into).collect();
        let bytes = Bytes::from(serde_json::to_vec(&json_list).unwrap_or_else(|_| b"[]".to_vec()));
        if let Some(r) = rev
            && let Ok(mut guard) = json_cache.write()
            && guard
                .as_ref()
                .is_none_or(|(cached_rev, _)| r >= *cached_rev)
        {
            *guard = Some((r, bytes.clone()));
        }
        bytes
    })
    .await
    {
        Ok(bytes) => (StatusCode::OK, JSON_CT, bytes).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "list_segments task join failure");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_info_exposes_non_empty_build_version() {
        let info = current_version_info();
        assert_eq!(info.name, "brouter-server");
        assert!(!info.version.is_empty());
        assert!(!info.version.starts_with('v'));
        let json = serde_json::to_value(&info).expect("serialize version info");
        assert_eq!(json["name"], "brouter-server");
        assert_eq!(json["version"], BUILD_VERSION);
    }

    #[test]
    fn bearer_prefix_matching_is_case_insensitive() {
        assert_eq!(strip_bearer_prefix("Bearer secret"), Some("secret"));
        assert_eq!(strip_bearer_prefix("bearer secret"), Some("secret"));
        assert_eq!(strip_bearer_prefix("BEARER secret"), Some("secret"));
        assert_eq!(strip_bearer_prefix("Basic secret"), None);
        assert_eq!(strip_bearer_prefix("Bearer"), None);
    }

    #[test]
    fn accepts_gzip_respects_q_values_and_wildcards() {
        let mut h = HeaderMap::new();
        assert!(!accepts_gzip(&h));

        h.insert(
            ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, deflate, br"),
        );
        assert!(accepts_gzip(&h));

        h.insert(
            ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0, br;q=1.0"),
        );
        assert!(!accepts_gzip(&h));

        h.insert(ACCEPT_ENCODING, HeaderValue::from_static("*;q=0.5"));
        assert!(accepts_gzip(&h));

        h.insert(
            ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0, *;q=1.0"),
        );
        assert!(!accepts_gzip(&h));
    }

    #[test]
    fn static_cache_control_matches_hashed_and_entrypoint_assets() {
        assert_eq!(static_asset_cache_control("/"), "no-cache");
        assert_eq!(static_asset_cache_control("/index.html"), "no-cache");
        assert_eq!(static_asset_cache_control("/map.js"), "no-cache");
        assert_eq!(
            static_asset_cache_control("/brouter-ui-1234abcd.wasm"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            static_asset_cache_control("/style-9876fedc.css"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            static_asset_cache_control("/vendor/leaflet.js"),
            "public, max-age=86400, stale-while-revalidate=604800"
        );
        assert_eq!(
            static_asset_cache_control("/assets/logo.svg"),
            "public, max-age=604800"
        );
    }

    #[tokio::test]
    async fn precompressed_docs_openapi_and_static_ui_headers() {
        use flate2::read::GzDecoder;
        use std::io::Read;
        use std::time::{SystemTime, UNIX_EPOCH};
        use tower::ServiceExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_http_cache_test_{nonce}"));
        let seg_dir = tmp.join("segments");
        let ui_dir = tmp.join("ui");
        std::fs::create_dir_all(&seg_dir).unwrap();
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(ui_dir.join("index.html"), "<html>hi</html>").unwrap();
        let wasm_bytes = b"fake wasm payload for precompressed gzip test";
        std::fs::write(ui_dir.join("brouter-ui-deadbeef.wasm"), wasm_bytes).unwrap();
        std::fs::write(
            ui_dir.join("brouter-ui-deadbeef.wasm.gz"),
            gzip_static_bytes(wasm_bytes),
        )
        .unwrap();

        let profiles_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::FileSegmentSource::new(&seg_dir)),
            profiles: Arc::new(
                ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                    .unwrap(),
            ),
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(10),
            route_cache_bytes: 64 * 1024 * 1024,
            use_rfc_mime_type: false,
            ui_dist_dir: Some(ui_dir),
            mcp: None,
        });

        // 1. Pre-compressed /api/openapi.yaml with Accept-Encoding: gzip (must NOT double-compress)
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/api/openapi.yaml")
                    .header(ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=300")
        );
        let gz_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoded = String::new();
        GzDecoder::new(&gz_bytes[..])
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, OPENAPI_YAML);

        // 2. Pre-compressed /api/docs with Accept-Encoding: gzip
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/api/docs")
                    .header(ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let gz_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoded = String::new();
        GzDecoder::new(&gz_bytes[..])
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, API_DOCS_HTML);

        // 3. Static UI Cache-Control & precompressed_gzip()
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/index.html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/brouter-ui-deadbeef.wasm")
                    .header(ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
        let vary = resp
            .headers()
            .get_all(VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            vary.to_ascii_lowercase().contains("accept-encoding"),
            "precompressed static asset must include Vary: Accept-Encoding, got {vary:?}"
        );
        let gz_wasm = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoded_wasm = Vec::new();
        GzDecoder::new(&gz_wasm[..])
            .read_to_end(&mut decoded_wasm)
            .unwrap();
        assert_eq!(decoded_wasm, wasm_bytes);

        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get("/brouter-ui-deadbeef.wasm")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
        let vary = resp
            .headers()
            .get_all(VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            vary.to_ascii_lowercase().contains("accept-encoding"),
            "uncompressed static asset must include Vary: Accept-Encoding, got {vary:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn profile_and_segment_list_caches_invalidate_on_in_place_edit() {
        use std::time::{SystemTime, UNIX_EPOCH};
        use tower::ServiceExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_http_list_inval_{nonce}"));
        let prof_dir = tmp.join("profiles");
        let seg_dir = tmp.join("segments");
        std::fs::create_dir_all(&prof_dir).unwrap();
        std::fs::create_dir_all(&seg_dir).unwrap();

        let profiles_fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let bikes_on = "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n";
        let bikes_off = "---context:global\nassign validForBikes 0\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n# changed\n";
        std::fs::write(prof_dir.join("alpha.brf"), bikes_on).unwrap();
        std::fs::write(seg_dir.join("E5_N50.rd5"), vec![1u8; 10]).unwrap();

        let store = ProfileStore::new(&profiles_fixture.join("lookups.dat"), &prof_dir, None, None)
            .unwrap();
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::FileSegmentSource::new(&seg_dir)),
            profiles: Arc::new(store),
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(10),
            route_cache_bytes: 64 * 1024 * 1024,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });

        let get_json = |uri: &'static str| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(axum::http::Request::get(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            }
        };

        let p1 = get_json("/api/profiles").await;
        assert_eq!(p1[0]["valid_for_bikes"], true);
        let s1 = get_json("/api/segments").await;
        assert_eq!(s1[0]["size_bytes"], 10);

        // Overwrite both files in place (directory mtime unchanged).
        std::fs::write(prof_dir.join("alpha.brf"), bikes_off).unwrap();
        std::fs::write(seg_dir.join("E5_N50.rd5"), vec![1u8; 20]).unwrap();

        let p2 = get_json("/api/profiles").await;
        assert_eq!(p2[0]["valid_for_bikes"], false);
        let s2 = get_json("/api/segments").await;
        assert_eq!(s2[0]["size_bytes"], 20);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn saturated_workers_reject_with_503_within_the_request_budget() {
        use tower::ServiceExt;

        let profiles_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::MemorySegmentSource::new()),
            profiles: Arc::new(
                ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                    .unwrap(),
            ),
            concurrency: Arc::new(Semaphore::new(0)),
            max_running_time: Duration::from_millis(100),
            route_cache_bytes: 64 * 1024 * 1024,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });
        let route = "/brouter?lonlats=8.72,50.00|8.73,50.01&profile=trekking";
        for request in [
            axum::http::Request::get(route).body(Body::empty()),
            axum::http::Request::post("/brouter/profile").body(Body::from("---context:way\n")),
        ] {
            let resp = app.clone().oneshot(request.unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                resp.headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("2")
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("server busy, try again shortly"));
        }
    }

    #[tokio::test]
    async fn shutdown_closed_pool_returns_503_with_retry_after_5() {
        use tower::ServiceExt;

        let profiles_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let concurrency = Arc::new(Semaphore::new(2));
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::MemorySegmentSource::new()),
            profiles: Arc::new(
                ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                    .unwrap(),
            ),
            concurrency: Arc::clone(&concurrency),
            max_running_time: Duration::from_secs(10),
            route_cache_bytes: 0,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });
        concurrency.close();

        let route = "/brouter?lonlats=8.72,50.00|8.73,50.01&profile=trekking";
        for request in [
            axum::http::Request::get(route).body(Body::empty()),
            axum::http::Request::post("/brouter").body(Body::from(
                "lonlats=8.72,50.00|8.73,50.01&profile=trekking",
            )),
            axum::http::Request::post("/brouter/profile").body(Body::from("---context:way\n")),
        ] {
            let resp = app.clone().oneshot(request.unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                resp.headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("5")
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("server shutting down"));
        }
    }

    #[tokio::test]
    async fn post_brouter_rejects_too_many_or_oversized_form_keys() {
        use tower::ServiceExt;

        let profiles_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::MemorySegmentSource::new()),
            profiles: Arc::new(
                ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                    .unwrap(),
            ),
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(10),
            route_cache_bytes: 0,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });

        let too_many = (0..257)
            .map(|i| format!("k{i}=1"))
            .collect::<Vec<_>>()
            .join("&");
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::post("/brouter")
                    .body(Body::from(too_many))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let long_key = format!("{}=1", "a".repeat(257));
        let resp = app
            .oneshot(
                axum::http::Request::post("/brouter")
                    .body(Body::from(long_key))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn preview_requests_do_not_wait_for_a_worker() {
        use tower::ServiceExt;

        let profiles = Arc::new(
            ProfileStore::new(
                std::path::Path::new("../../fixtures/profiles2/lookups.dat"),
                "../../fixtures/profiles2",
                None,
                None,
            )
            .unwrap(),
        );
        let concurrency = Arc::new(Semaphore::new(1));
        let app = build_router(AppState {
            segments: Arc::new(brouter_mapaccess::MemorySegmentSource::new()),
            profiles,
            concurrency: Arc::clone(&concurrency),
            max_running_time: Duration::from_secs(20),
            route_cache_bytes: 0,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        });
        let get = |preview: &str| {
            let uri = format!("/brouter?lonlats=8.72,50.00|8.73,50.01&profile=trekking{preview}");
            axum::http::Request::get(uri).body(Body::empty()).unwrap()
        };
        // An idle worker takes it: the request fails only because there is no map data.
        let resp = app.clone().oneshot(get("&preview=1")).await.unwrap();
        assert_ne!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let _busy = concurrency.acquire().await.unwrap();
        let started = Instant::now();
        let resp = app.oneshot(get("&preview=1")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn server_timing_header_is_opt_in_and_reports_stage_durations() {
        use brouter_map_creator::{MapCreatorConfig, build_segments};
        use std::time::{SystemTime, UNIX_EPOCH};
        use tower::ServiceExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_http_timing_test_{nonce}"));
        let seg_dir = tmp.join("segments");
        build_segments(&MapCreatorConfig {
            pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
            lookups_path: PathBuf::from("../../fixtures/profiles2/lookups.dat"),
            filter_profile_path: PathBuf::from("../../fixtures/profiles2/all.brf"),
            report_profile_path: Some(PathBuf::from("../../fixtures/profiles2/trekking.brf")),
            check_profile_path: Some(PathBuf::from("../../fixtures/profiles2/softaccess.brf")),
            elevation_dir: Some(PathBuf::from("../../fixtures/map-creator")),
            elevation_fallback_dir: None,
            output_dir: seg_dir.clone(),
            skip_encoding_check: true,
        })
        .expect("build_segments failed");

        let profiles_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        let state = AppState {
            segments: Arc::new(brouter_mapaccess::FileSegmentSource::new(&seg_dir)),
            profiles: Arc::new(
                ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                    .unwrap(),
            ),
            concurrency: Arc::new(Semaphore::new(2)),
            max_running_time: Duration::from_secs(30),
            route_cache_bytes: 64 * 1024 * 1024,
            use_rfc_mime_type: false,
            ui_dist_dir: None,
            mcp: None,
        };
        let uri = "/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&format=geojson&timode=3";

        let default_app = build_router(state.clone());
        let resp = default_app
            .oneshot(
                axum::http::Request::get(uri)
                    .header("origin", "http://localhost:1234")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get("server-timing").is_none(),
            "Server-Timing must be absent unless --timing-headers is enabled"
        );
        let default_expose = resp
            .headers()
            .get_all("access-control-expose-headers")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            !default_expose.to_ascii_lowercase().contains("server-timing"),
            "default CORS must not expose Server-Timing, got {default_expose:?}"
        );

        let timed_app = build_router_with_options(
            state,
            RouterOptions {
                timing_headers: true,
                express_permits: None,
            },
        );
        let resp = timed_app
            .oneshot(
                axum::http::Request::get(uri)
                    .header("origin", "http://localhost:1234")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let header = resp
            .headers()
            .get("server-timing")
            .and_then(|v| v.to_str().ok())
            .expect("Server-Timing header present when enabled")
            .to_owned();
        let expected_names = ["parse", "queue", "profile", "route", "total"];
        let parts: Vec<&str> = header.split(',').map(str::trim).collect();
        assert_eq!(
            parts.len(),
            expected_names.len(),
            "unexpected Server-Timing header: {header}"
        );
        let mut durations = Vec::new();
        for (part, expected) in parts.iter().zip(expected_names) {
            let mut kv = part.split(';');
            assert_eq!(kv.next().unwrap().trim(), expected, "metric order: {header}");
            let dur = kv
                .next()
                .expect("dur parameter")
                .trim()
                .strip_prefix("dur=")
                .expect("dur= parameter");
            let value: f64 = dur.parse().expect("numeric duration");
            assert!(
                value.is_finite() && value >= 0.0,
                "duration {expected} must be non-negative finite, got {dur}"
            );
            let decimals = dur.split_once('.').map_or(0, |(_, frac)| frac.len());
            assert_eq!(decimals, 3, "duration must be formatted to 3 decimals: {dur}");
            durations.push(value);
        }
        let total = durations.last().copied().unwrap();
        let route = durations[3];
        assert!(
            total + 0.001 >= route,
            "total duration {total} must cover route duration {route}"
        );
        let expose = resp
            .headers()
            .get_all("access-control-expose-headers")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            expose.to_ascii_lowercase().contains("server-timing"),
            "CORS must expose Server-Timing when enabled, got {expose:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

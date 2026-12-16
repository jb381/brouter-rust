//! Axum HTTP router implementing upstream `/brouter`, `/brouter/profile`,
//! plus `/api/profiles`, `/api/segments`, and optional static UI serving.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use brouter_core::{RoutingEngine, RoutingError};
use brouter_mapaccess::{SegmentBounds, SegmentSource};
use brouter_mcp::{
    BrouterMcpServer, McpConfig, ProfileRepository, StreamableHttpServerConfig,
    streamable_http_service,
};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::docs::API_DOCS_HTML;
use crate::params::{parse_form_urlencoded, parse_route_params};
use crate::profiles::{ProfileStore, ProfileStoreError};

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
            if let Some(port) = origin.strip_prefix(prefix).and_then(|r| r.strip_prefix(':')) {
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

#[derive(Clone)]
struct McpGuardState {
    bearer_token: Option<Arc<String>>,
    shutdown_ct: CancellationToken,
}

async fn mcp_guard_middleware(
    State(guard): State<McpGuardState>,
    req: Request,
    next: Next,
) -> Response {
    if guard.shutdown_ct.is_cancelled() {
        return (StatusCode::SERVICE_UNAVAILABLE, "server shutting down\n").into_response();
    }
    // Allow CORS preflight OPTIONS without auth; enforce Bearer auth on actual MCP calls
    if req.method() != Method::OPTIONS
        && let Some(expected) = &guard.bearer_token
    {
        let provided = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        let ok = provided.is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()));
        if !ok {
            let mut headers = HeaderMap::new();
            headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return (StatusCode::UNAUTHORIZED, headers, "Unauthorized\n").into_response();
        }
    }

    tokio::select! {
        biased;
        () = guard.shutdown_ct.cancelled() => {
            (StatusCode::SERVICE_UNAVAILABLE, "server shutting down\n").into_response()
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
    pub max_running_time: Duration,
    pub use_rfc_mime_type: bool,
    pub ui_dist_dir: Option<PathBuf>,
    pub mcp: Option<McpHttpConfig>,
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

#[derive(Debug, Serialize)]
struct SegmentInfoJson {
    name: String,
    min_lon: i32,
    min_lat: i32,
    max_lon: i32,
    max_lat: i32,
    size_bytes: u64,
}

impl From<SegmentBounds> for SegmentInfoJson {
    fn from(b: SegmentBounds) -> Self {
        Self {
            name: b.name,
            min_lon: b.lon_min,
            min_lat: b.lat_min,
            max_lon: b.lon_max,
            max_lat: b.lat_max,
            size_bytes: b.size_bytes,
        }
    }
}

/// Builds the complete Axum router with CORS, gzip compression, optional `/mcp`, `/api/docs`, and optional static UI.
pub fn build_router(state: AppState) -> Router {
    let ui_dir = state.ui_dist_dir.clone();
    let mcp_cfg = state.mcp.clone();
    let shared_segments = Arc::clone(&state.segments);
    let shared_profiles = Arc::clone(&state.profiles);
    let shared_concurrency = Arc::clone(&state.concurrency);
    let max_running_time = state.max_running_time;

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
        .with_state(state);

    if let Some(dir) = ui_dir {
        api = api.fallback_service(ServeDir::new(dir).append_index_html_on_directories(true));
    }

    // Apply gzip compression and permissive CORS ONLY to standard API/static routes
    let mut app = Router::new().merge(
        api.layer(CompressionLayer::new())
            .layer(CorsLayer::permissive()),
    );

    if let Some(cfg) = mcp_cfg {
        let mcp_server = BrouterMcpServer::with_shared_semaphore(
            shared_segments,
            shared_profiles as Arc<dyn ProfileRepository>,
            shared_concurrency,
            McpConfig {
                max_concurrency: 1, // ignored because shared semaphore is supplied
                timeout: max_running_time,
                ui_base_url: cfg.ui_base_url,
                openapi_yaml: Some(OPENAPI_YAML.to_owned()),
                export_dir: cfg.export_dir,
                offline: cfg.offline,
                geocode_base_url: cfg.geocode_base_url,
                allow_nominatim_fallback: cfg.allow_nominatim_fallback,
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
            .layer(middleware::from_fn_with_state(
                guard_state,
                mcp_guard_middleware,
            ))
            .layer(mcp_cors);

        app = app.merge(mcp_router);
    }

    app.layer(TraceLayer::new_for_http())
}

async fn handle_version() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    (StatusCode::OK, headers, axum::Json(current_version_info())).into_response()
}

async fn handle_openapi_yaml() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/yaml; charset=utf-8"),
    );
    (StatusCode::OK, headers, OPENAPI_YAML).into_response()
}

async fn handle_api_docs() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (StatusCode::OK, headers, API_DOCS_HTML).into_response()
}

async fn handle_robots() -> &'static str {
    "User-agent: *\nDisallow: /\n"
}

async fn handle_route_get(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    execute_route(state, query).await
}

async fn handle_route_body(
    State(state): State<AppState>,
    Query(mut query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let text = String::from_utf8_lossy(&body);
    let body_params = parse_form_urlencoded(&text);
    for (k, v) in body_params {
        query.insert(k, v);
    }
    execute_route(state, query).await
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn execute_route(state: AppState, raw_params: HashMap<String, String>) -> Response {
    let started = Instant::now();
    let parsed = match parse_route_params(&raw_params) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "invalid /brouter request");
            return (StatusCode::BAD_REQUEST, format!("{e}\n")).into_response();
        }
    };
    let log_profile = parsed.profile.clone();
    let log_wpts = parsed.request.waypoints.len();
    let log_nogos = parsed.request.nogos.len();
    let log_alt = parsed.request.alternative_idx;

    let permit = match state.concurrency.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "server shutting down\n",
            )
                .into_response();
        }
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(Arc::clone(&cancel));
    let worker_cancel = Arc::clone(&cancel);

    let profiles = Arc::clone(&state.profiles);
    let segments = Arc::clone(&state.segments);
    let req = parsed.request;
    let profile_name = parsed.profile;
    let overrides = parsed.profile_overrides;
    let use_rfc_mime = state.use_rfc_mime_type;
    let explicit_format = parsed.explicit_format;

    let mut handle = tokio::task::spawn_blocking(move || {
        // Hold permit until blocking work actually completes (even on timeout/disconnect)
        let _permit = permit;
        let profile = match profiles.get_compiled(&profile_name, &overrides) {
            Ok(p) => p,
            Err(ProfileStoreError::NotFound(name)) => {
                return Err(RoutingError::InvalidRequest(format!("profile {name} not found")));
            }
            Err(e) => return Err(RoutingError::InvalidRequest(e.to_string())),
        };
        if worker_cancel.load(Ordering::Relaxed) {
            return Err(RoutingError::Cancelled);
        }
        let engine = RoutingEngine::new(segments, profile);
        engine.route_with_cancel(&req, worker_cancel)
    });

    let res = tokio::select! {
        r = &mut handle => r,
        () = tokio::time::sleep(state.max_running_time) => {
            cancel.store(true, Ordering::Relaxed);
            return (StatusCode::REQUEST_TIMEOUT, "operation killed by thread-priority-watchdog after timeout\n").into_response();
        }
    };

    match res {
        Ok(Ok(output)) => {
            let dist_m = output.track.as_ref().map_or(0, |t| t.distance);
            tracing::info!(
                profile = %log_profile,
                waypoints = log_wpts,
                nogos = log_nogos,
                alt = log_alt,
                dist_m,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "routed /brouter"
            );
            let mut headers = HeaderMap::new();
            let mime = match explicit_format {
                Some(_) => {
                    if use_rfc_mime && output.mime_type == "application/vnd.geo+json" {
                        "application/geo+json"
                    } else {
                        output.mime_type
                    }
                }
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
            (StatusCode::OK, headers, output.formatted).into_response()
        }
        Ok(Err(RoutingError::Cancelled)) => {
            tracing::warn!(profile = %log_profile, elapsed_ms = started.elapsed().as_millis() as u64, "routing cancelled");
            (StatusCode::REQUEST_TIMEOUT, "routing cancelled\n").into_response()
        }
        Ok(Err(RoutingError::Timeout(ms))) => {
            tracing::warn!(profile = %log_profile, timeout_ms = ms, "routing timed out");
            (
                StatusCode::REQUEST_TIMEOUT,
                format!("operation timed out after {ms} ms\n"),
            )
                .into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(
                profile = %log_profile,
                waypoints = log_wpts,
                nogos = log_nogos,
                error = %e,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "routing failed"
            );
            (StatusCode::BAD_REQUEST, format!("{e}\n")).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("internal routing task failure: {e}\n"),
        )
            .into_response(),
    }
}

async fn handle_profile_upload_new(State(state): State<AppState>, body: Bytes) -> Response {
    upload_profile_inner(state, None, body).await
}

async fn handle_profile_upload_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    upload_profile_inner(state, Some(id), body).await
}

async fn upload_profile_inner(
    state: AppState,
    id: Option<String>,
    body: Bytes,
) -> Response {
    let permit = match state.concurrency.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                headers,
                "{\"error\":\"shutting down\"}",
            )
                .into_response();
        }
    };
    let text = String::from_utf8_lossy(&body).into_owned();
    let profiles = Arc::clone(&state.profiles);
    let res = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        profiles.upload_custom(id.as_deref(), &text)
    })
    .await;

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );

    match res {
        Ok(Ok(profile_id)) => {
            let payload = serde_json::json!({ "profileid": profile_id }).to_string();
            (StatusCode::OK, headers, payload).into_response()
        }
        Ok(Err(e)) => {
            let payload = serde_json::json!({ "error": e.to_string() }).to_string();
            (StatusCode::OK, headers, payload).into_response()
        }
        Err(e) => {
            let payload = serde_json::json!({ "error": format!("internal error: {e}") }).to_string();
            (StatusCode::INTERNAL_SERVER_ERROR, headers, payload).into_response()
        }
    }
}

async fn handle_list_profiles(State(state): State<AppState>) -> Response {
    let profiles = Arc::clone(&state.profiles);
    match tokio::task::spawn_blocking(move || profiles.list_profiles()).await {
        Ok(Ok(list)) => axum::Json(list).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn handle_get_profile_source(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let profiles = Arc::clone(&state.profiles);
    match tokio::task::spawn_blocking(move || profiles.read_source(&name)).await {
        Ok(Ok(src)) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            (StatusCode::OK, headers, src).into_response()
        }
        Ok(Err(ProfileStoreError::NotFound(n))) => {
            (StatusCode::NOT_FOUND, format!("profile {n} not found")).into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn handle_list_segments(State(state): State<AppState>) -> Response {
    let segments = Arc::clone(&state.segments);
    match tokio::task::spawn_blocking(move || segments.list_segments()).await {
        Ok(list) => {
            let json_list: Vec<SegmentInfoJson> = list.into_iter().map(Into::into).collect();
            axum::Json(json_list).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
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
}

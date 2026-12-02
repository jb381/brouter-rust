//! Axum HTTP router implementing upstream `/brouter`, `/brouter/profile`,
//! plus `/api/profiles`, `/api/segments`, and optional static UI serving.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use brouter_core::{RoutingEngine, RoutingError};
use brouter_mapaccess::{FileSegmentSource, SegmentBounds, SegmentSource};
use serde::Serialize;
use tokio::sync::Semaphore;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::params::{parse_form_urlencoded, parse_route_params};
use crate::profiles::{ProfileStore, ProfileStoreError};

/// Embedded OpenAPI 3.1 YAML specification served at `GET /api/openapi.yaml`.
pub const OPENAPI_YAML: &str = include_str!("../../../docs/openapi.yaml");

/// Shared server state passed to Axum handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    pub segments: Arc<FileSegmentSource>,
    pub profiles: Arc<ProfileStore>,
    pub concurrency: Arc<Semaphore>,
    pub max_running_time: Duration,
    pub use_rfc_mime_type: bool,
    pub ui_dist_dir: Option<PathBuf>,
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

/// Builds the complete Axum router with CORS, gzip compression, and optional static UI.
pub fn build_router(state: AppState) -> Router {
    let ui_dir = state.ui_dist_dir.clone();
    let mut app = Router::new()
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
        .route("/api/openapi.yaml", get(handle_openapi_yaml))
        .route("/robots.txt", get(handle_robots))
        .with_state(state);

    if let Some(dir) = ui_dir {
        app = app.fallback_service(ServeDir::new(dir).append_index_html_on_directories(true));
    }

    app.layer(CompressionLayer::new())
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
}

async fn handle_openapi_yaml() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/yaml; charset=utf-8"),
    );
    (StatusCode::OK, headers, OPENAPI_YAML).into_response()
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
    let segments: Arc<dyn SegmentSource> = Arc::clone(&state.segments) as Arc<dyn SegmentSource>;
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

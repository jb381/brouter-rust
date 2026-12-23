//! Axum HTTP handlers for `GET /api/pois/status` and `POST /api/pois/query`.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use brouter_pois::{PoiCoverage, PoiQueryRequest, PoiQueryResponse, PoiResultSource};
use serde_json::json;

use crate::http::AppState;
use crate::pois::service::{PoiServiceError, disabled_poi_status};

/// `GET /api/pois/status` — reports whether a local POI index is configured, active release,
/// freshness timestamp, and tile counts without waking unnecessary tile reads.
pub async fn handle_poi_status(State(state): State<AppState>) -> Response {
    let status = match &state.pois {
        Some(svc) => {
            let svc = svc.clone();
            match tokio::task::spawn_blocking(move || svc.status()).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, "poi status task join failure");
                    disabled_poi_status()
                }
            }
        }
        None => disabled_poi_status(),
    };
    ([(CACHE_CONTROL, "no-cache")], Json(status)).into_response()
}

/// `POST /api/pois/query` — executes a local bbox or corridor POI query with explicit coverage
/// reporting (`complete`, `partial`, or `uncovered`) so hybrid clients know precisely whether to
/// trust the result or blend/fall back to live Postpass/Overpass APIs.
pub async fn handle_poi_query(
    State(state): State<AppState>,
    Json(request): Json<PoiQueryRequest>,
) -> Response {
    let Some(svc) = &state.pois else {
        let resp = PoiQueryResponse {
            source: PoiResultSource::LocalIndex,
            release: None,
            built_at: None,
            source_timestamp: None,
            coverage: PoiCoverage::Uncovered,
            required_cells: 0,
            covered_cells: 0,
            tiles_read: 0,
            truncated: false,
            pois: Vec::new(),
        };
        return ([(CACHE_CONTROL, "no-cache")], Json(resp)).into_response();
    };

    match svc.query(request).await {
        Ok(resp) => ([(CACHE_CONTROL, "no-cache")], Json(resp)).into_response(),
        Err(PoiServiceError::InvalidQuery(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": msg, "code": "invalid_query" })),
        )
            .into_response(),
        Err(PoiServiceError::LimitExceeded(msg)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": msg, "code": "limit_exceeded" })),
        )
            .into_response(),
        Err(PoiServiceError::Busy) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "POI service busy", "code": "busy" })),
        )
            .into_response(),
        Err(PoiServiceError::Timeout) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({ "error": "POI query timed out", "code": "timeout" })),
        )
            .into_response(),
        Err(PoiServiceError::Internal(msg)) => {
            tracing::error!(error = %msg, "internal POI query error");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "internal POI query error", "code": "internal" })),
            )
                .into_response()
        }
    }
}

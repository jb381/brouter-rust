//! Async POI query service isolating filesystem/decompression work behind a dedicated
//! concurrency semaphore and strict per-query deadline.

use std::sync::Arc;
use std::time::Duration;

use brouter_pois::{
    CLASSIFICATION_SCHEMA_VERSION, PoiCategory, PoiError, PoiQueryLimits, PoiQueryRequest,
    PoiQueryResponse, PoiStatusResponse, execute_poi_query, schema_fingerprint_hex,
};
use thiserror::Error;
use tokio::sync::Semaphore;

use crate::pois::store::FilePoiStore;

const DEFAULT_POI_CONCURRENCY: usize = 2;
const DEFAULT_POI_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum PoiServiceError {
    #[error("{0}")]
    InvalidQuery(String),
    #[error("{0}")]
    LimitExceeded(String),
    #[error("POI query service busy, try again shortly")]
    Busy,
    #[error("POI query timed out")]
    Timeout,
    #[error("POI storage error: {0}")]
    Internal(String),
}

/// Shared POI service attached to `AppState`.
#[derive(Debug)]
pub struct PoiService {
    store: Arc<FilePoiStore>,
    concurrency: Arc<Semaphore>,
    deadline: Duration,
    limits: PoiQueryLimits,
}

impl PoiService {
    pub fn from_file_store(store: Arc<FilePoiStore>) -> Self {
        Self {
            store,
            concurrency: Arc::new(Semaphore::new(DEFAULT_POI_CONCURRENCY)),
            deadline: DEFAULT_POI_DEADLINE,
            limits: PoiQueryLimits::default(),
        }
    }

    pub fn status(&self) -> PoiStatusResponse {
        self.store.status()
    }

    /// Executes a POI query on `spawn_blocking` while holding a dedicated concurrency permit
    /// until the blocking worker actually finishes.
    pub async fn query(
        &self,
        request: PoiQueryRequest,
    ) -> std::result::Result<PoiQueryResponse, PoiServiceError> {
        let permit = tokio::time::timeout(
            self.deadline,
            Arc::clone(&self.concurrency).acquire_owned(),
        )
        .await
        .map_err(|_| PoiServiceError::Busy)?
        .map_err(|_| PoiServiceError::Busy)?;

        let store = Arc::clone(&self.store);
        let limits = self.limits;
        let handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            execute_poi_query(store.as_ref(), &request, &limits)
        });

        match tokio::time::timeout(self.deadline, handle).await {
            Ok(Ok(Ok(resp))) => Ok(resp),
            Ok(Ok(Err(PoiError::InvalidQuery(m)))) => Err(PoiServiceError::InvalidQuery(m)),
            Ok(Ok(Err(PoiError::LimitExceeded(m)))) => Err(PoiServiceError::LimitExceeded(m)),
            Ok(Ok(Err(e))) => Err(PoiServiceError::Internal(e.to_string())),
            Ok(Err(e)) => Err(PoiServiceError::Internal(format!("POI worker failed: {e}"))),
            Err(_) => Err(PoiServiceError::Timeout),
        }
    }
}

/// Status returned when `--pois` is not configured on the server.
pub fn disabled_poi_status() -> PoiStatusResponse {
    PoiStatusResponse {
        enabled: false,
        available: false,
        release: None,
        schema: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at: None,
        source_timestamp: None,
        tile_count: 0,
        present_tile_count: 0,
        empty_tile_count: 0,
        total_records: 0,
        categories: PoiCategory::ALL.to_vec(),
    }
}

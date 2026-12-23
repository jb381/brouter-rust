//! Async POI query service isolating filesystem/decompression work behind a dedicated
//! concurrency semaphore and strict per-query deadline.

use std::sync::Arc;
use std::time::Duration;

use brouter_pois::{
    CLASSIFICATION_SCHEMA_VERSION, PoiCategory, PoiError, PoiQueryLimits, PoiQueryRequest,
    PoiQueryResponse, PoiSource, PoiStatusResponse, execute_poi_query, schema_fingerprint_hex,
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

/// Shared POI service attached to `AppState` (and injectable into `BrouterMcpServer`).
#[derive(Debug)]
pub struct PoiService {
    source: Arc<dyn PoiSource>,
    file_store: Option<Arc<FilePoiStore>>,
    concurrency: Arc<Semaphore>,
    deadline: Duration,
    limits: PoiQueryLimits,
}

impl PoiService {
    pub fn from_file_store(store: Arc<FilePoiStore>) -> Self {
        let source: Arc<dyn PoiSource> = store.clone();
        Self {
            source,
            file_store: Some(store),
            concurrency: Arc::new(Semaphore::new(DEFAULT_POI_CONCURRENCY)),
            deadline: DEFAULT_POI_DEADLINE,
            limits: PoiQueryLimits::default(),
        }
    }

    pub fn from_source(source: Arc<dyn PoiSource>) -> Self {
        Self {
            source,
            file_store: None,
            concurrency: Arc::new(Semaphore::new(DEFAULT_POI_CONCURRENCY)),
            deadline: DEFAULT_POI_DEADLINE,
            limits: PoiQueryLimits::default(),
        }
    }

    pub fn source(&self) -> Arc<dyn PoiSource> {
        Arc::clone(&self.source)
    }

    pub fn status(&self) -> PoiStatusResponse {
        if let Some(fs) = &self.file_store {
            return fs.status();
        }
        match self.source.current_snapshot() {
            Some(snap) => PoiStatusResponse {
                enabled: true,
                available: true,
                release: Some(snap.manifest.release.clone()),
                schema: snap.manifest.schema_version,
                schema_fingerprint: snap.manifest.schema_fingerprint.clone(),
                built_at: Some(snap.manifest.built_at),
                source_timestamp: snap.manifest.source_timestamp,
                tile_count: snap.tiles.len(),
                present_tile_count: snap.present_tile_count,
                empty_tile_count: snap.empty_tile_count,
                total_records: snap.total_records,
                categories: snap.manifest.categories.clone(),
            },
            None => PoiStatusResponse {
                enabled: true,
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
            },
        }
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

        let source = Arc::clone(&self.source);
        let limits = self.limits;
        let handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            execute_poi_query(source.as_ref(), &request, &limits)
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

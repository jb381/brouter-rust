//! Error types for `brouter-pois`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PoiError {
    #[error("invalid POI tile name `{0}`")]
    InvalidTileName(String),

    #[error("invalid query: {0}")]
    InvalidQuery(String),

    #[error("query limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("invalid coverage polygon: {0}")]
    InvalidPolygon(String),

    #[error("invalid coverage mask: {0}")]
    InvalidCoverageMask(String),

    #[error("invalid .bpoi tile: {0}")]
    InvalidTile(String),

    #[error("incompatible .bpoi schema: expected version {expected_version} ({expected_fingerprint:#018x}), got version {actual_version} ({actual_fingerprint:#018x})")]
    IncompatibleSchema {
        expected_version: u32,
        expected_fingerprint: u64,
        actual_version: u32,
        actual_fingerprint: u64,
    },

    #[error("invalid manifest: {0}")]
    InvalidManifest(String),

    #[error("tile storage error: {0}")]
    Storage(String),
}

pub type Result<T> = std::result::Result<T, PoiError>;

//! Error types for `brouter-map-creator`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MapCreatorError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("PBF decode error: {0}")]
    Pbf(String),

    #[error("expression/profile error: {0}")]
    Expression(#[from] brouter_expressions::ExprError),

    #[error("codec error: {0}")]
    Codec(#[from] brouter_codec::CodecError),

    #[error("mapaccess error: {0}")]
    MapAccess(#[from] brouter_mapaccess::MapAccessError),

    #[error("POI error: {0}")]
    Poi(#[from] brouter_pois::PoiError),

    #[error("invalid map data: {0}")]
    InvalidData(String),
}

pub type Result<T> = std::result::Result<T, MapCreatorError>;

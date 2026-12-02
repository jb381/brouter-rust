use thiserror::Error;

#[derive(Debug, Error)]
pub enum RoutingError {
    #[error("map access error: {0}")]
    MapAccess(#[from] brouter_mapaccess::MapAccessError),

    #[error("expression error: {0}")]
    Expression(#[from] brouter_expressions::ExprError),

    #[error("{0}")]
    InvalidRequest(String),

    #[error("{0}-position not mapped in existing datafile")]
    WaypointNotMapped(String),

    #[error("no track found ({0})")]
    NoTrackFound(String),

    #[error("routing island detected for section {0}")]
    IslandDetected(usize),

    #[error("waypoint in restricted nogo area: {0}")]
    WaypointInNogo(String),

    #[error("operation timed out after {0} ms")]
    Timeout(u64),

    #[error("operation cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, RoutingError>;

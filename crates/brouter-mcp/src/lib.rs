//! Model Context Protocol (MCP) server for BRouter Rust built on `rmcp`.

pub mod repository;
pub mod server;
pub mod types;

pub use repository::{
    ProfileChoiceOption, ProfileInfo, ProfileParamInfo, ProfileRepoError, ProfileRepository,
};
pub use server::{BrouterMcpServer, McpConfig, serve_stdio};
pub use types::{
    BoundingBox, Coordinate, GetPointInfoRequest, GetPointInfoResponse, GetProfileSourceRequest,
    GetProfileSourceResponse, ListProfilesRequest, ListProfilesResponse, ListSegmentsResponse,
    NogoCircleInput, PlanRoundtripRequest, PlanRouteRequest, PointInfoItem, RouteSummaryResponse,
    SegmentTileInfo, TagDistanceShare, TurnInstruction, ValidateProfileRequest,
    ValidateProfileResponse,
};

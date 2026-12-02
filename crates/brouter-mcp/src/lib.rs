//! Model Context Protocol (MCP) server for BRouter Rust built on `rmcp`.

pub mod geocode;
pub mod repository;
pub mod server;
pub mod types;

pub use repository::{
    ProfileChoiceOption, ProfileInfo, ProfileParamInfo, ProfileRepoError, ProfileRepository,
};
pub use server::{
    BrouterMcpServer, LocalSessionManager, McpConfig, StreamableHttpServerConfig,
    StreamableHttpService, serve_stdio, streamable_http_service,
};
pub use types::{
    BoundingBox, Coordinate, ExportRouteGpxRequest, ExportRouteGpxResponse, GeocodeHit,
    GeocodeRequest, GeocodeResponse, GetPointInfoRequest, GetPointInfoResponse,
    GetProfileSourceRequest, GetProfileSourceResponse, ListProfilesRequest, ListProfilesResponse,
    ListSegmentsResponse, NogoCircleInput, NogoShapeInput, PlanRoundtripRequest, PlanRouteRequest,
    PointInfoItem, RouteSummaryResponse, SegmentTileInfo, TagDistanceShare, TurnInstruction,
    ValidateProfileRequest, ValidateProfileResponse,
};

//! `rmcp`-based Model Context Protocol server exposing BRouter routing tools & resources.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use brouter_core::{
    EngineMode, NogoArea, OutputFormat, RoutingEngine, RoutingError, RoutingRequest,
    TurnInstructionMode,
};
use brouter_mapaccess::SegmentSource;
use brouter_util::RawCoord;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    ErrorData as McpError, Implementation, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::repository::ProfileRepository;
use crate::types::{
    Coordinate, GetPointInfoRequest, GetPointInfoResponse, GetProfileSourceRequest,
    GetProfileSourceResponse, ListProfilesRequest, ListProfilesResponse, ListSegmentsResponse,
    NogoCircleInput, PlanRoundtripRequest, PlanRouteRequest, PointInfoItem, RouteSummaryResponse,
    SegmentTileInfo, ValidateProfileRequest, ValidateProfileResponse, summarize_route,
    to_waypoint_input,
};

const MAX_WAYPOINTS: usize = 50;
const MAX_NOGOS: usize = 50;
const MAX_INFO_POINTS: usize = 50;

/// Runtime configuration for [`BrouterMcpServer`].
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Maximum concurrent CPU-bound routing/profile worker tasks.
    pub max_concurrency: usize,
    /// Per-call deadline covering both queue admission and worker execution.
    pub timeout: Duration,
    /// Optional base URL of the running `brouter-ui` web app (e.g. `http://127.0.0.1:17777`)
    /// used to attach clickable map permalinks to route responses.
    pub ui_base_url: Option<String>,
    /// Optional OpenAPI 3.1 YAML specification exposed at `brouter://openapi`.
    pub openapi_yaml: Option<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            timeout: Duration::from_secs(60),
            ui_base_url: None,
            openapi_yaml: None,
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// BRouter MCP server handling `tools/*` and `resources/*` via `rmcp`.
#[derive(Clone)]
pub struct BrouterMcpServer {
    segments: Arc<dyn SegmentSource>,
    profiles: Arc<dyn ProfileRepository>,
    concurrency: Arc<Semaphore>,
    timeout: Duration,
    ui_base_url: Option<String>,
    openapi_yaml: Option<String>,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for BrouterMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrouterMcpServer")
            .field("timeout", &self.timeout)
            .field("ui_base_url", &self.ui_base_url)
            .finish_non_exhaustive()
    }
}

impl BrouterMcpServer {
    pub fn new(
        segments: Arc<dyn SegmentSource>,
        profiles: Arc<dyn ProfileRepository>,
        config: McpConfig,
    ) -> Self {
        Self {
            segments,
            profiles,
            concurrency: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
            timeout: config.timeout.max(Duration::from_secs(1)),
            ui_base_url: config.ui_base_url,
            openapi_yaml: config.openapi_yaml,
            tool_router: Self::tool_router(),
        }
    }

    /// Executes CPU-bound or blocking work under a single deadline covering both semaphore
    /// queue admission and execution, while honoring MCP client cancellation (`ctx.ct`).
    /// The semaphore permit stays owned by the blocking worker until it exits.
    async fn run_blocking_cancellable<T, F>(
        &self,
        ctx: &RequestContext<RoleServer>,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(Arc<AtomicBool>, Duration) -> Result<T, String> + Send + 'static,
    {
        if ctx.ct.is_cancelled() {
            return Err("operation cancelled".to_owned());
        }
        let deadline = Instant::now() + self.timeout;
        let timeout_secs = self.timeout.as_secs();

        let permit = tokio::select! {
            biased;
            () = ctx.ct.cancelled() => {
                return Err("operation cancelled".to_owned());
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("operation timed out waiting for worker after {timeout_secs} s"));
            }
            acq = self.concurrency.clone().acquire_owned() => {
                acq.map_err(|_| "server shutting down".to_owned())?
            }
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("operation timed out after {timeout_secs} s"));
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let _cancel_guard = CancelOnDrop(Arc::clone(&cancel));
        let worker_cancel = Arc::clone(&cancel);

        let mut handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if worker_cancel.load(Ordering::Relaxed) {
                return Err("operation cancelled".to_owned());
            }
            work(worker_cancel, remaining)
        });

        tokio::select! {
            biased;
            () = ctx.ct.cancelled() => {
                cancel.store(true, Ordering::Relaxed);
                Err("operation cancelled".to_owned())
            }
            () = tokio::time::sleep_until(deadline) => {
                cancel.store(true, Ordering::Relaxed);
                Err(format!("operation timed out after {timeout_secs} s"))
            }
            res = &mut handle => match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("internal worker failure: {e}")),
            }
        }
    }

    fn convert_nogos(nogos: &[NogoCircleInput]) -> Result<Vec<NogoArea>, String> {
        if nogos.len() > MAX_NOGOS {
            return Err(format!("too many nogo areas (max {MAX_NOGOS})"));
        }
        let mut out = Vec::with_capacity(nogos.len());
        for (idx, n) in nogos.iter().enumerate() {
            n.validate()?;
            out.push(NogoArea::circle(
                format!("nogo{idx}"),
                RawCoord::from_lon_lat(n.lon, n.lat),
                n.radius_m,
                n.weight,
            ));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_route_summary(
        &self,
        ctx: &RequestContext<RoleServer>,
        profile_name: String,
        overrides: HashMap<String, String>,
        mut req: RoutingRequest,
        permalink_waypoints: Vec<Coordinate>,
        nogos_input: Vec<NogoCircleInput>,
        max_turns: usize,
        include_gpx: bool,
        include_geojson: bool,
    ) -> Result<RouteSummaryResponse, String> {
        let profiles = Arc::clone(&self.profiles);
        let segments = Arc::clone(&self.segments);
        let ui_url = self.ui_base_url.clone();
        let alt = req.alternative_idx;
        let has_overrides = !overrides.is_empty();
        let has_heading = req.heading.is_some();

        self.run_blocking_cancellable(ctx, move |cancel, remaining| {
            let compiled = profiles
                .get_compiled(&profile_name, &overrides)
                .map_err(|e| e.to_string())?;
            if cancel.load(Ordering::Relaxed) {
                return Err("operation cancelled".to_owned());
            }
            let remaining_ms = remaining.as_millis().clamp(1, u128::from(u64::MAX)) as u64;
            req.timeout_ms = Some(remaining_ms);
            let engine = RoutingEngine::new(segments, compiled);
            let output = engine.route_with_cancel(&req, cancel).map_err(|e| match e {
                RoutingError::Cancelled => "routing cancelled".to_owned(),
                other => other.to_string(),
            })?;
            summarize_route(
                &output,
                &profile_name,
                alt,
                &permalink_waypoints,
                &nogos_input,
                has_overrides,
                has_heading,
                max_turns,
                include_gpx,
                include_geojson,
                ui_url.as_deref(),
            )
        })
        .await
    }
}

#[tool_router]
impl BrouterMcpServer {
    /// Lists installed BRouter `.brf` routing profiles with vehicle flags and tunable `%param%` overrides.
    #[tool(
        name = "list_profiles",
        description = "List available BRouter .brf routing profiles (bike, car, foot) along with their tunable %param% options.",
        annotations(
            title = "List Routing Profiles",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_profiles(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<ListProfilesRequest>,
    ) -> Result<Json<ListProfilesResponse>, String> {
        let profiles = Arc::clone(&self.profiles);
        let mode = req.mode.as_deref().map(str::to_ascii_lowercase);
        if let Some(ref m) = mode
            && !matches!(m.as_str(), "bike" | "car" | "foot")
        {
            return Err(format!(
                "invalid mode `{m}`: expected `bike`, `car`, or `foot`"
            ));
        }
        let mut list = self
            .run_blocking_cancellable(&ctx, move |_cancel, _rem| {
                profiles.list_profiles().map_err(|e| e.to_string())
            })
            .await?;

        if let Some(m) = mode {
            list.retain(|p| match m.as_str() {
                "bike" => p.valid_for_bikes,
                "car" => p.valid_for_cars,
                "foot" => p.valid_for_foot,
                _ => true,
            });
        }
        Ok(Json(ListProfilesResponse {
            count: list.len(),
            profiles: list,
        }))
    }

    /// Reads the raw `.brf` script source for a named routing profile.
    #[tool(
        name = "get_profile_source",
        description = "Read the raw .brf profile source code for a named routing profile (e.g. 'trekking', 'gravel', 'fastbike').",
        annotations(
            title = "Get Profile Source",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_profile_source(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<GetProfileSourceRequest>,
    ) -> Result<Json<GetProfileSourceResponse>, String> {
        let profiles = Arc::clone(&self.profiles);
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err("profile `name` must not be empty".to_owned());
        }
        let name_for_task = name.clone();
        let source = self
            .run_blocking_cancellable(&ctx, move |_cancel, _rem| {
                profiles
                    .read_source(&name_for_task)
                    .map_err(|e| e.to_string())
            })
            .await?;
        Ok(Json(GetProfileSourceResponse { name, source }))
    }

    /// Lists installed 5°×5° `.rd5` map tiles and their geographic coverage bounds.
    #[tool(
        name = "list_segments",
        description = "List installed 5x5 degree .rd5 routing segment files and their longitude/latitude bounding boxes so you know which geographic regions are routable.",
        annotations(
            title = "List Installed Map Segments",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_segments(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<ListSegmentsResponse>, String> {
        let segments = Arc::clone(&self.segments);
        let tiles: Vec<SegmentTileInfo> = self
            .run_blocking_cancellable(&ctx, move |_cancel, _rem| {
                Ok(segments
                    .list_segments()
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
            .await?;
        Ok(Json(ListSegmentsResponse {
            count: tiles.len(),
            segments: tiles,
        }))
    }

    /// Computes a point-to-point or multi-waypoint outdoor/road route with elevation, surface breakdown, turns, and optional GPX/GeoJSON.
    #[tool(
        name = "plan_route",
        description = "Compute a real OpenStreetMap route between 2 or more waypoints using BRouter. Returns distance, filtered elevation gain, travel time, OSM highway/surface breakdown, turn-by-turn instructions, an optional web UI permalink, and optional GPX/GeoJSON.",
        annotations(
            title = "Plan Route",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn plan_route(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<PlanRouteRequest>,
    ) -> Result<Json<RouteSummaryResponse>, String> {
        if req.waypoints.len() < 2 {
            return Err("plan_route requires at least 2 waypoints".to_owned());
        }
        if req.waypoints.len() > MAX_WAYPOINTS {
            return Err(format!("too many waypoints (max {MAX_WAYPOINTS})"));
        }
        for (idx, wp) in req.waypoints.iter().enumerate() {
            wp.validate(&format!("waypoints[{idx}]"))?;
        }
        if req.alternative_idx > 3 {
            return Err("alternative_idx must be between 0 and 3".to_owned());
        }
        let timode = req.turn_instruction_mode.unwrap_or(3);
        if !(0..=9).contains(&timode) {
            return Err(format!(
                "invalid turn_instruction_mode `{timode}`: must be between 0 and 9"
            ));
        }
        let nogos = Self::convert_nogos(&req.nogos)?;

        let last_idx = req.waypoints.len() - 1;
        let wp_inputs = req
            .waypoints
            .iter()
            .enumerate()
            .map(|(idx, wp)| {
                let default_name = if idx == 0 {
                    "from".to_owned()
                } else if idx == last_idx {
                    "to".to_owned()
                } else {
                    format!("via{idx}")
                };
                to_waypoint_input(wp, default_name)
            })
            .collect();

        let mut routing_req = RoutingRequest::new(wp_inputs);
        routing_req.format = OutputFormat::GeoJson;
        routing_req.alternative_idx = req.alternative_idx;
        routing_req.nogos = nogos;
        routing_req.turn_instruction_mode = Some(TurnInstructionMode::from_code(timode));
        if let Some(h) = req.heading_deg {
            if !h.is_finite() || !(-360.0..=360.0).contains(&h) {
                return Err("heading_deg must be finite and in [-360, 360]".to_owned());
            }
            routing_req.heading = Some(h.round() as i32);
        }

        let summary = self
            .execute_route_summary(
                &ctx,
                req.profile,
                req.profile_overrides,
                routing_req,
                req.waypoints,
                req.nogos,
                req.max_turns,
                req.include_gpx,
                req.include_geojson,
            )
            .await?;
        Ok(Json(summary))
    }

    /// Generates a circular loop route starting and ending at one coordinate.
    #[tool(
        name = "plan_roundtrip",
        description = "Generate a circular roundtrip loop route starting and ending at a single coordinate using BRouter's roundtrip engine mode.",
        annotations(
            title = "Plan Roundtrip Loop",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn plan_roundtrip(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<PlanRoundtripRequest>,
    ) -> Result<Json<RouteSummaryResponse>, String> {
        req.start.validate("start")?;
        if req.alternative_idx > 3 {
            return Err("alternative_idx must be between 0 and 3".to_owned());
        }
        let radius_km = req.radius_km.unwrap_or(5.0);
        if !radius_km.is_finite() || radius_km <= 0.0 || radius_km > 100.0 {
            return Err("radius_km must be finite and in (0, 100]".to_owned());
        }
        if let Some(dir) = req.direction_deg
            && (!dir.is_finite() || !(-360.0..=360.0).contains(&dir))
        {
            return Err("direction_deg must be finite and in [-360, 360]".to_owned());
        }
        if let Some(pts) = req.loop_points
            && !(3..=12).contains(&pts)
        {
            return Err("loop_points must be between 3 and 12".to_owned());
        }
        let nogos = Self::convert_nogos(&req.nogos)?;

        let mut routing_req =
            RoutingRequest::new(vec![to_waypoint_input(&req.start, "start".to_owned())]);
        routing_req.engine_mode = EngineMode::Roundtrip;
        routing_req.format = OutputFormat::GeoJson;
        routing_req.alternative_idx = req.alternative_idx;
        routing_req.nogos = nogos;
        routing_req.roundtrip_distance_m = Some(radius_km * 1000.0);
        routing_req.roundtrip_direction_deg = req.direction_deg;
        routing_req.roundtrip_points = req.loop_points;
        routing_req.allow_same_way_back = req.allow_same_way_back;
        routing_req.turn_instruction_mode = Some(TurnInstructionMode::from_code(3));

        let summary = self
            .execute_route_summary(
                &ctx,
                req.profile,
                req.profile_overrides,
                routing_req,
                vec![req.start],
                req.nogos,
                req.max_turns,
                req.include_gpx,
                req.include_geojson,
            )
            .await?;
        Ok(Json(summary))
    }

    /// Queries elevation and snapped OSM road tags at one or more coordinates.
    #[tool(
        name = "get_point_info",
        description = "Query elevation (meters) and nearest snapped OSM road/path tags for one or more coordinates using installed .rd5 segments.",
        annotations(
            title = "Get Point Elevation & Way Info",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_point_info(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<GetPointInfoRequest>,
    ) -> Result<Json<GetPointInfoResponse>, String> {
        if req.points.is_empty() {
            return Err("get_point_info requires at least 1 coordinate".to_owned());
        }
        if req.points.len() > MAX_INFO_POINTS {
            return Err(format!("too many points (max {MAX_INFO_POINTS})"));
        }
        for (idx, pt) in req.points.iter().enumerate() {
            pt.validate(&format!("points[{idx}]"))?;
        }

        let profiles = Arc::clone(&self.profiles);
        let segments = Arc::clone(&self.segments);
        let profile_name = req.profile;
        let points = req.points;

        let results = self
            .run_blocking_cancellable(&ctx, move |cancel, _rem| {
                let compiled = profiles
                    .get_compiled(&profile_name, &HashMap::new())
                    .map_err(|e| e.to_string())?;
                let raw_coords: Vec<RawCoord> = points
                    .iter()
                    .map(|pt| RawCoord::from_lon_lat(pt.lon, pt.lat))
                    .collect();
                let wp_inputs: Vec<_> = points
                    .iter()
                    .enumerate()
                    .map(|(i, pt)| to_waypoint_input(pt, format!("info{i}")))
                    .collect();
                let r = RoutingRequest::new(wp_inputs);
                let engine = RoutingEngine::new(Arc::clone(&segments), Arc::clone(&compiled));
                let batch = engine.points_info_with_cancel(&raw_coords, &r, Arc::clone(&cancel));
                let mut items = Vec::with_capacity(points.len());
                for (pt, res) in points.iter().zip(batch) {
                    match res {
                        Ok(info) => {
                            let snapped = info.snapped.to_lon_lat();
                            items.push(PointInfoItem {
                                input_lon: pt.lon,
                                input_lat: pt.lat,
                                snapped_lon: Some(snapped.lon),
                                snapped_lat: Some(snapped.lat),
                                elevation_m: info.elevation_m(),
                                way_tags: info.way_tags,
                                error: None,
                            });
                        }
                        Err(RoutingError::Cancelled) => {
                            return Err("operation cancelled".to_owned());
                        }
                        Err(e) => items.push(PointInfoItem {
                            input_lon: pt.lon,
                            input_lat: pt.lat,
                            snapped_lon: None,
                            snapped_lat: None,
                            elevation_m: None,
                            way_tags: None,
                            error: Some(e.to_string()),
                        }),
                    }
                }
                Ok(GetPointInfoResponse {
                    profile: profile_name,
                    results: items,
                })
            })
            .await?;

        Ok(Json(results))
    }

    /// Validates a custom `.brf` profile script against `lookups.dat` and optionally saves it for routing.
    #[tool(
        name = "validate_profile",
        description = "Compile and validate a custom .brf routing profile against lookups.dat. Set save=true to store it as a custom profile ID usable in plan_route (can overwrite existing_id).",
        annotations(
            title = "Validate or Save Custom Profile",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn validate_profile(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<ValidateProfileRequest>,
    ) -> Result<Json<ValidateProfileResponse>, String> {
        let profiles = Arc::clone(&self.profiles);
        let resp = self
            .run_blocking_cancellable(&ctx, move |cancel, _rem| {
                if cancel.load(Ordering::Relaxed) {
                    return Err("operation cancelled".to_owned());
                }
                if req.save {
                    // Validate first so cancellation before publish never overwrites stored state
                    let _ = profiles
                        .validate_only(&req.source)
                        .map_err(|e| e.to_string())?;
                    if cancel.load(Ordering::Relaxed) {
                        return Err("operation cancelled".to_owned());
                    }
                    let (saved_id, profile) = profiles
                        .upload_custom(req.existing_id.as_deref(), &req.source)
                        .map_err(|e| e.to_string())?;
                    Ok(ValidateProfileResponse {
                        valid: true,
                        saved_profile_id: Some(saved_id),
                        profile,
                    })
                } else {
                    let profile = profiles
                        .validate_only(&req.source)
                        .map_err(|e| e.to_string())?;
                    Ok(ValidateProfileResponse {
                        valid: true,
                        saved_profile_id: None,
                        profile,
                    })
                }
            })
            .await?;

        Ok(Json(resp))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BrouterMcpServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("brouter-rust", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "BRouter Rust outdoor & road routing MCP server. Call `list_segments` to see installed geographic coverage and `list_profiles` to inspect available .brf profiles and tunable %param% overrides before calling `plan_route`, `plan_roundtrip`, or `get_point_info`.",
            )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = vec![
            Resource::new("brouter://profiles", "profiles")
                .with_title("Installed Routing Profiles")
                .with_description(
                    "JSON catalog of installed .brf profiles and tunable %param% metadata.",
                )
                .with_mime_type("application/json"),
            Resource::new("brouter://segments", "segments")
                .with_title("Installed .rd5 Segments")
                .with_description(
                    "JSON list of installed 5x5 degree .rd5 routing tiles and bounding boxes.",
                )
                .with_mime_type("application/json"),
        ];
        if self.openapi_yaml.is_some() {
            resources.push(
                Resource::new("brouter://openapi", "openapi")
                    .with_title("BRouter HTTP OpenAPI 3.1 Specification")
                    .with_description(
                        "OpenAPI 3.1 YAML specification for the BRouter Rust HTTP server.",
                    )
                    .with_mime_type("application/yaml"),
            );
        }
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        match uri.as_str() {
            "brouter://profiles" => {
                let profiles = Arc::clone(&self.profiles);
                let list = self
                    .run_blocking_cancellable(&context, move |_cancel, _rem| {
                        profiles.list_profiles().map_err(|e| e.to_string())
                    })
                    .await
                    .map_err(|e| McpError::internal_error(e, None))?;
                let json = serde_json::to_string_pretty(&list)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("application/json".to_owned()),
                        text: json,
                        meta: None,
                    },
                ])
                .into())
            }
            "brouter://segments" => {
                let segments = Arc::clone(&self.segments);
                let tiles: Vec<SegmentTileInfo> = self
                    .run_blocking_cancellable(&context, move |_cancel, _rem| {
                        Ok(segments
                            .list_segments()
                            .into_iter()
                            .map(Into::into)
                            .collect())
                    })
                    .await
                    .map_err(|e| McpError::internal_error(e, None))?;
                let json = serde_json::to_string_pretty(&tiles)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("application/json".to_owned()),
                        text: json,
                        meta: None,
                    },
                ])
                .into())
            }
            "brouter://openapi" => {
                let Some(yaml) = &self.openapi_yaml else {
                    return Err(McpError::resource_not_found(
                        "OpenAPI specification is not configured",
                        None,
                    ));
                };
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::TextResourceContents {
                        uri,
                        mime_type: Some("application/yaml".to_owned()),
                        text: yaml.clone(),
                        meta: None,
                    },
                ])
                .into())
            }
            _ => Err(McpError::resource_not_found(
                format!("unknown resource URI: {uri}"),
                None,
            )),
        }
    }
}

/// Runs [`BrouterMcpServer`] over standard input/output (MCP stdio transport) until EOF.
pub async fn serve_stdio(
    server: BrouterMcpServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = server.serve(rmcp::transport::stdio()).await?;
    let _ = service.waiting().await?;
    Ok(())
}

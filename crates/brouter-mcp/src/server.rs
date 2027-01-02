//! `rmcp`-based Model Context Protocol server exposing BRouter routing tools & resources.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use brouter_core::{
    EngineMode, NogoArea, OutputFormat, RoutingError, RoutingRequest, TurnInstructionMode,
    format_track,
};
use brouter_mapaccess::{MapAccessError, SegmentSource};
use brouter_service::{
    CommitGate, JobClass, JobContext, JobError, JobLimits, ProfileRepository, ProfileStoreError,
    RouteError, RouteService, TempFileGuard, WorkerPool, classify_point_query,
    classify_route_request,
};
use brouter_util::RawCoord;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    ErrorData as McpError, Implementation, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ResourceTemplate, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
pub use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
pub use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::geocode::{GeocodeCache, build_geocode_client, run_geocode_with_cache};
use crate::types::{
    Coordinate, ExportRouteGpxRequest, ExportRouteGpxResponse, GeocodeRequest, GeocodeResponse,
    GetPointInfoRequest, GetPointInfoResponse, GetProfileSourceRequest, GetProfileSourceResponse,
    IndexedField, ListProfilesRequest, ListProfilesResponse, ListSegmentsResponse, NogoCircleInput,
    NogoShapeInput, PlanRoundtripRequest, PlanRouteRequest, PointInfoItem, ProfileInfo,
    RouteRequestParams, RouteSummaryResponse, SegmentTileInfo, ValidateProfileRequest,
    ValidateProfileResponse, build_ui_permalink, round_distance_km, summarize_route,
    to_waypoint_input, track_bbox, validate_export_filename,
};

const MAX_WAYPOINTS: usize = 50;
const MAX_NOGOS: usize = 50;
const MAX_INFO_POINTS: usize = 50;
const MAX_CONCURRENT_GEOCODES: usize = 4;
const MAX_CONCURRENT_METADATA: usize = 8;

static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Runtime configuration for [`BrouterMcpServer`].
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Maximum concurrent CPU-bound routing/profile worker tasks.
    pub max_concurrency: usize,
    /// Extra permits reserved for short routes that run while all normal workers are busy.
    pub express_permits: usize,
    /// Per-call deadline covering both queue admission and worker execution.
    pub timeout: Duration,
    /// Finished-route cache budget in bytes (`0` disables caching).
    pub route_cache_bytes: usize,
    /// Optional base URL of the running `brouter-ui` web app (e.g. `http://127.0.0.1:17777`)
    /// used to attach clickable map permalinks to route responses.
    pub ui_base_url: Option<String>,
    /// Optional OpenAPI 3.1 YAML specification exposed at `brouter://openapi`.
    pub openapi_yaml: Option<String>,
    /// Optional directory where `export_route_gpx` is allowed to write `.gpx` files.
    pub export_dir: Option<PathBuf>,
    /// When `true`, disables outbound network tools such as `geocode`.
    pub offline: bool,
    /// Optional override URL for Photon geocoding (used for self-hosted Photon or tests).
    pub geocode_base_url: Option<String>,
    /// Opt-in flag enabling rate-limited public Nominatim fallback if Photon is unreachable (default `false`).
    pub allow_nominatim_fallback: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            express_permits: 1,
            timeout: Duration::from_secs(60),
            route_cache_bytes: brouter_service::DEFAULT_ROUTE_CACHE_BYTES,
            ui_base_url: None,
            openapi_yaml: None,
            export_dir: None,
            offline: false,
            geocode_base_url: None,
            allow_nominatim_fallback: false,
        }
    }
}

#[derive(Debug)]
struct SharedMcpConfig {
    ui_base_url: Option<String>,
    openapi_yaml: Option<String>,
    export_dir: Option<PathBuf>,
    offline: bool,
    geocode_base_url: Option<String>,
    allow_nominatim_fallback: bool,
}

struct PinnedExportDir {
    canonical_dir: PathBuf,
    dir_handle: fs::File,
    #[cfg(unix)]
    expected_id: (u64, u64),
}

/// BRouter MCP server handling `tools/*` and `resources/*` via `rmcp`.
#[derive(Clone)]
pub struct BrouterMcpServer {
    routes: RouteService,
    metadata_workers: WorkerPool,
    config: Arc<SharedMcpConfig>,
    geocode_permits: Arc<Semaphore>,
    geocode_cache: Arc<GeocodeCache>,
    http_client: Arc<OnceLock<Result<reqwest::Client, String>>>,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for BrouterMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrouterMcpServer")
            .field("timeout", &self.routes.timeout())
            .field("ui_base_url", &self.config.ui_base_url)
            .field("export_dir", &self.config.export_dir)
            .field("offline", &self.config.offline)
            .finish_non_exhaustive()
    }
}

impl BrouterMcpServer {
    pub fn new(
        segments: Arc<dyn SegmentSource>,
        profiles: Arc<dyn ProfileRepository>,
        config: McpConfig,
    ) -> Self {
        let workers =
            WorkerPool::with_express_permits(config.max_concurrency, config.express_permits);
        let timeout = config.timeout.max(Duration::from_secs(1));
        let route_cache_bytes = config.route_cache_bytes;
        Self::with_routes(
            RouteService::new(segments, profiles, workers, timeout)
                .with_route_cache_bytes(route_cache_bytes),
            config,
        )
    }

    /// Creates a [`BrouterMcpServer`] on an existing [`RouteService`], sharing its workers,
    /// segments, and profiles (for example with an Axum server mounting `/mcp` alongside
    /// `/brouter`). `config.max_concurrency` and `config.timeout` do not apply here.
    pub fn with_routes(routes: RouteService, config: McpConfig) -> Self {
        let metadata_workers = config.max_concurrency.max(MAX_CONCURRENT_METADATA);
        let shared_config = Arc::new(SharedMcpConfig {
            ui_base_url: config.ui_base_url,
            openapi_yaml: config.openapi_yaml,
            export_dir: config.export_dir,
            offline: config.offline,
            geocode_base_url: config.geocode_base_url,
            allow_nominatim_fallback: config.allow_nominatim_fallback,
        });
        Self {
            routes,
            metadata_workers: WorkerPool::new(metadata_workers),
            config: shared_config,
            geocode_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_GEOCODES)),
            geocode_cache: Arc::new(GeocodeCache::new()),
            http_client: Arc::new(OnceLock::new()),
            tool_router: Self::tool_router(),
        }
    }

    fn geocode_client(&self) -> Result<&reqwest::Client, String> {
        self.http_client
            .get_or_init(build_geocode_client)
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Runs lightweight discovery work on dedicated workers so listing profiles or segments
    /// and reading resources do not stall behind long-running A* routes.
    async fn run_metadata<T, F>(
        &self,
        ctx: &RequestContext<RoleServer>,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&JobContext) -> Result<T, String> + Send + 'static,
    {
        let limits = JobLimits::new(self.routes.timeout());
        self.run_on(&self.metadata_workers, ctx, JobClass::Normal, limits, work)
            .await
    }

    /// Runs CPU-bound routing or profile work on the shared routing workers.
    async fn run_routing<T, F>(
        &self,
        ctx: &RequestContext<RoleServer>,
        class: JobClass,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&JobContext) -> Result<T, String> + Send + 'static,
    {
        let limits = self.routes.job_limits(Duration::ZERO);
        self.run_on(self.routes.workers(), ctx, class, limits, work)
            .await
    }

    async fn run_on<T, F>(
        &self,
        workers: &WorkerPool,
        ctx: &RequestContext<RoleServer>,
        class: JobClass,
        limits: JobLimits,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&JobContext) -> Result<T, String> + Send + 'static,
    {
        workers
            .run(class, limits, ctx.ct.cancelled(), work)
            .await
            .map_err(|e| e.to_string())?
    }

    fn convert_nogos(
        nogos: &[NogoCircleInput],
        polylines: &[NogoShapeInput],
        polygons: &[NogoShapeInput],
    ) -> Result<Vec<NogoArea>, String> {
        let total = nogos
            .len()
            .saturating_add(polylines.len())
            .saturating_add(polygons.len());
        if total > MAX_NOGOS {
            return Err(format!("too many nogo areas (max {MAX_NOGOS})"));
        }
        let mut out = Vec::with_capacity(total);
        for (idx, n) in nogos.iter().enumerate() {
            n.validate()?;
            out.push(NogoArea::circle(
                format!("nogo{idx}"),
                RawCoord::from_lon_lat(n.lon, n.lat),
                n.radius_m,
                n.weight,
            ));
        }
        for (idx, pl) in polylines.iter().enumerate() {
            pl.validate(false, IndexedField("nogo_polylines", idx))?;
            out.push(pl.to_nogo_area(format!("nogo_polyline{idx}"), false));
        }
        for (idx, pg) in polygons.iter().enumerate() {
            pg.validate(true, IndexedField("nogo_polygons", idx))?;
            out.push(pg.to_nogo_area(format!("nogo_polygon{idx}"), true));
        }
        Ok(out)
    }

    fn route_output_format(include_gpx: bool, include_geojson: bool) -> (OutputFormat, bool) {
        match (include_gpx, include_geojson) {
            (false, false) => (OutputFormat::GeoJson, true),
            (true, false) => (OutputFormat::Gpx, false),
            (_, true) => (OutputFormat::GeoJson, false),
        }
    }

    fn prepare_point_to_point_request(
        tool_name: &str,
        route: &RouteRequestParams,
        format: OutputFormat,
        skip_format: bool,
        track_name: Option<String>,
    ) -> Result<RoutingRequest, String> {
        if route.waypoints.len() < 2 {
            return Err(format!("{tool_name} requires at least 2 waypoints"));
        }
        if route.waypoints.len() > MAX_WAYPOINTS {
            return Err(format!("too many waypoints (max {MAX_WAYPOINTS})"));
        }
        for (idx, wp) in route.waypoints.iter().enumerate() {
            wp.validate(IndexedField("waypoints", idx))?;
        }
        if route.alternative_idx > 3 {
            return Err("alternative_idx must be between 0 and 3".to_owned());
        }
        let timode = route.turn_instruction_mode.unwrap_or(3);
        if !(0..=9).contains(&timode) {
            return Err(format!(
                "invalid turn_instruction_mode `{timode}`: must be between 0 and 9"
            ));
        }
        let nogos = Self::convert_nogos(&route.nogos, &route.nogo_polylines, &route.nogo_polygons)?;

        let last_idx = route.waypoints.len() - 1;
        let wp_inputs = route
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
        routing_req.format = format;
        routing_req.skip_format = skip_format;
        routing_req.alternative_idx = route.alternative_idx;
        routing_req.nogos = nogos;
        routing_req.turn_instruction_mode = Some(TurnInstructionMode::from_code(timode));
        routing_req.track_name = track_name;
        if let Some(h) = route.heading_deg {
            if !h.is_finite() || !(-360.0..=360.0).contains(&h) {
                return Err("heading_deg must be finite and in [-360, 360]".to_owned());
            }
            routing_req.heading = Some(h.round() as i32);
        }
        Ok(routing_req)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_route_summary(
        &self,
        ctx: &RequestContext<RoleServer>,
        profile_name: String,
        overrides: HashMap<String, String>,
        req: RoutingRequest,
        permalink_waypoints: Vec<Coordinate>,
        nogos_input: Vec<NogoCircleInput>,
        nogo_polygons_input: Vec<NogoShapeInput>,
        has_polylines: bool,
        max_turns: usize,
        include_gpx: bool,
        include_geojson: bool,
    ) -> Result<RouteSummaryResponse, String> {
        let config = Arc::clone(&self.config);
        let class = classify_route_request(&req);
        let alt = req.alternative_idx;
        let has_heading = req.heading.is_some();

        let started = Instant::now();
        let (routed, _) = self
            .routes
            .route_async(
                class,
                self.routes.job_limits(Duration::ZERO),
                ctx.ct.cancelled(),
                &profile_name,
                &overrides,
                &req,
            )
            .await
            .map_err(|e| e.to_string())?
            .map_err(route_error_message)?;
        let output = routed.output;
        let limits = self.routes.job_limits(started.elapsed());
        self.run_on(&self.metadata_workers, ctx, class, limits, move |_job| {
            summarize_route(
                output,
                &profile_name,
                alt,
                &permalink_waypoints,
                &nogos_input,
                &nogo_polygons_input,
                &overrides,
                has_heading,
                has_polylines,
                max_turns,
                include_gpx,
                include_geojson,
                config.ui_base_url.as_deref(),
            )
        })
        .await
    }

    #[cfg(unix)]
    fn dir_identity(meta: &fs::Metadata) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }

    fn verify_pinned_dir(
        canonical_dir: &Path,
        #[cfg(unix)] expected_id: (u64, u64),
    ) -> Result<(), String> {
        let cur_canon = fs::canonicalize(canonical_dir)
            .map_err(|e| format!("export directory is no longer accessible: {e}"))?;
        if cur_canon != canonical_dir {
            return Err("export directory changed concurrently; aborting export".to_owned());
        }
        #[cfg(unix)]
        {
            let cur_meta = fs::symlink_metadata(canonical_dir)
                .map_err(|e| format!("failed reading export directory metadata: {e}"))?;
            if !cur_meta.is_dir() || Self::dir_identity(&cur_meta) != expected_id {
                return Err(
                    "export directory was replaced concurrently; aborting export".to_owned(),
                );
            }
        }
        Ok(())
    }

    fn pin_and_precheck_export_dir(
        export_dir: &Path,
        filename: &str,
        overwrite: bool,
    ) -> Result<PinnedExportDir, String> {
        let canonical_dir = fs::canonicalize(export_dir).map_err(|e| {
            tracing::error!(error = %e, "export directory is not accessible");
            "export directory is not accessible".to_owned()
        })?;
        // Hold an open handle to pin the directory inode from pre-check through publish
        let dir_handle = fs::File::open(&canonical_dir).map_err(|e| {
            tracing::error!(error = %e, "export directory is not accessible");
            "export directory is not accessible".to_owned()
        })?;
        let dir_meta = dir_handle.metadata().map_err(|e| {
            tracing::error!(error = %e, "export directory metadata error");
            "export directory metadata error".to_owned()
        })?;
        if !dir_meta.is_dir() {
            return Err("configured export_dir is not a directory".to_owned());
        }
        #[cfg(unix)]
        let expected_id = Self::dir_identity(&dir_meta);

        let dest_path = canonical_dir.join(filename);
        if let Ok(meta) = fs::symlink_metadata(&dest_path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to overwrite symlink `{filename}` in export_dir"
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "destination `{filename}` in export_dir is not a regular file"
                ));
            }
            if !overwrite {
                return Err(format!(
                    "file `{filename}` already exists in export_dir; pass overwrite=true to replace it"
                ));
            }
        }

        Ok(PinnedExportDir {
            canonical_dir,
            dir_handle,
            #[cfg(unix)]
            expected_id,
        })
    }

    fn write_gpx_atomic(
        pinned: PinnedExportDir,
        filename: &str,
        gpx_bytes: &[u8],
        overwrite: bool,
        gate: &CommitGate,
    ) -> Result<PathBuf, String> {
        let PinnedExportDir {
            canonical_dir,
            dir_handle,
            #[cfg(unix)]
            expected_id,
        } = pinned;
        let dest_path = canonical_dir.join(filename);

        let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = canonical_dir.join(format!(
            ".brouter_export.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        Self::verify_pinned_dir(
            &canonical_dir,
            #[cfg(unix)]
            expected_id,
        )?;
        // Arm temp-file cleanup ONLY after exclusive creation succeeds
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("failed creating temp export file: {e}"))?;
        let mut guard = TempFileGuard::new(tmp_path.clone());
        f.write_all(gpx_bytes)
            .map_err(|e| format!("failed writing GPX export file: {e}"))?;
        f.sync_data()
            .map_err(|e| format!("failed syncing GPX export file: {e}"))?;
        drop(f);

        // Serialize final cancellation check with entering the commit phase
        if !gate.begin_commit() {
            return Err(JobError::Cancelled.to_string());
        }

        Self::verify_pinned_dir(
            &canonical_dir,
            #[cfg(unix)]
            expected_id,
        )?;
        if overwrite {
            if let Ok(meta) = fs::symlink_metadata(&dest_path) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to overwrite symlink `{filename}` in export_dir"
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(format!(
                        "destination `{filename}` in export_dir is not a regular file"
                    ));
                }
            }
            fs::rename(&tmp_path, &dest_path)
                .map_err(|e| format!("failed publishing GPX export file: {e}"))?;
            guard.disarm();
        } else {
            fs::hard_link(&tmp_path, &dest_path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    format!(
                        "file `{filename}` already exists in export_dir; pass overwrite=true to replace it"
                    )
                } else {
                    format!("failed publishing GPX export file: {e}")
                }
            })?;
            // TempFileGuard removes the temporary hard-link alias on drop
        }

        drop(dir_handle);
        Ok(dest_path)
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
        let profiles = Arc::clone(self.routes.profiles());
        let mode = req.mode.as_deref().map(str::to_ascii_lowercase);
        if let Some(ref m) = mode
            && !matches!(m.as_str(), "bike" | "car" | "foot")
        {
            return Err(format!(
                "invalid mode `{m}`: expected `bike`, `car`, or `foot`"
            ));
        }
        let mut list = self
            .run_metadata(&ctx, move |_job| {
                let list = profiles.list_profiles().map_err(|e| e.to_string())?;
                Ok(list.iter().map(ProfileInfo::from).collect::<Vec<_>>())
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
        let profiles = Arc::clone(self.routes.profiles());
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err("profile `name` must not be empty".to_owned());
        }
        let name_for_task = name.clone();
        let source = self
            .run_metadata(&ctx, move |_job| {
                profiles.read_source(&name_for_task).map_err(|e| match e {
                    ProfileStoreError::NotFound(_) => {
                        format!("{e}. Call list_profiles to see available profile names.")
                    }
                    other => other.to_string(),
                })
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
        let segments = Arc::clone(self.routes.segments());
        let tiles: Vec<SegmentTileInfo> = self
            .run_metadata(&ctx, move |_job| {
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
        let (format, skip_format) =
            Self::route_output_format(req.include_gpx, req.include_geojson);
        let routing_req = Self::prepare_point_to_point_request(
            "plan_route",
            &req.route,
            format,
            skip_format,
            None,
        )?;
        let has_polylines = !req.route.nogo_polylines.is_empty();
        let summary = self
            .execute_route_summary(
                &ctx,
                req.route.profile,
                req.route.profile_overrides,
                routing_req,
                req.route.waypoints,
                req.route.nogos,
                req.route.nogo_polygons,
                has_polylines,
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
        if !radius_km.is_finite() || !(0.1..=100.0).contains(&radius_km) {
            return Err("radius_km must be finite and in [0.1, 100]".to_owned());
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
        let has_polylines = !req.nogo_polylines.is_empty();
        let nogos = Self::convert_nogos(&req.nogos, &req.nogo_polylines, &req.nogo_polygons)?;

        let (format, skip_format) =
            Self::route_output_format(req.include_gpx, req.include_geojson);
        let mut routing_req =
            RoutingRequest::new(vec![to_waypoint_input(&req.start, "start".to_owned())]);
        routing_req.engine_mode = EngineMode::Roundtrip;
        routing_req.format = format;
        routing_req.skip_format = skip_format;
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
                req.nogo_polygons,
                has_polylines,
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
            pt.validate(IndexedField("points", idx))?;
        }

        let routes = self.routes.clone();
        let profile_name = req.profile;
        let class = classify_point_query(req.points.len());
        let points = req.points;

        let results = self
            .run_routing(&ctx, class, move |job| {
                let raw_coords: Vec<RawCoord> = points
                    .iter()
                    .map(|pt| RawCoord::from_lon_lat(pt.lon, pt.lat))
                    .collect();
                let batch = routes
                    .points_info(job, &profile_name, &raw_coords)
                    .map_err(route_error_message)?;
                let mut items = Vec::with_capacity(points.len());
                for (pt, res) in points.iter().zip(batch) {
                    match res {
                        Ok(info) => {
                            let input = RawCoord::from_lon_lat(pt.lon, pt.lat);
                            let snapped = info.snapped.to_lon_lat();
                            let snap_dist_m = brouter_util::geo::distance(
                                input.ilon,
                                input.ilat,
                                info.snapped.ilon,
                                info.snapped.ilat,
                            );
                            items.push(PointInfoItem {
                                input_lon: pt.lon,
                                input_lat: pt.lat,
                                snapped_lon: Some(snapped.lon),
                                snapped_lat: Some(snapped.lat),
                                snap_distance_m: Some((snap_dist_m * 10.0).round() / 10.0),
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
                            snap_distance_m: None,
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
        let profiles = Arc::clone(self.routes.profiles());
        let resp = if req.save {
            self.run_routing(&ctx, JobClass::Upload, move |job| {
                // Compile while cancellable and enter the commit phase right before writing.
                let mut enter_commit = || {
                    if job.gate().begin_commit() {
                        Ok(())
                    } else {
                        Err(ProfileStoreError::Cancelled)
                    }
                };
                let (saved_id, summary) = profiles
                    .save_custom(req.existing_id.as_deref(), &req.source, &mut enter_commit)
                    .map_err(|e| e.to_string())?;
                Ok(ValidateProfileResponse {
                    valid: true,
                    saved_profile_id: Some(saved_id),
                    profile: ProfileInfo::from(&summary),
                })
            })
            .await?
        } else {
            self.run_routing(&ctx, JobClass::Express, move |_job| {
                let summary = profiles
                    .validate_source(&req.source)
                    .map_err(|e| e.to_string())?;
                Ok(ValidateProfileResponse {
                    valid: true,
                    saved_profile_id: None,
                    profile: ProfileInfo::from(&summary),
                })
            })
            .await?
        };

        Ok(Json(resp))
    }

    /// Resolves a place name, address, or landmark to WGS84 coordinates using OpenStreetMap Photon (with opt-in Nominatim fallback).
    #[tool(
        name = "geocode",
        description = "Resolve a place name, address, or landmark to WGS84 (lon, lat) coordinates using OpenStreetMap Photon (with optional rate-limited Nominatim fallback enabled via --allow-nominatim-fallback). Disabled when the server runs with --offline.",
        annotations(
            title = "Geocode Place or Address",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn geocode(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<GeocodeRequest>,
    ) -> Result<Json<GeocodeResponse>, String> {
        if self.config.offline {
            return Err("geocoding is disabled in --offline mode".to_owned());
        }
        let client = self.geocode_client()?;
        let timeout = self.routes.timeout();
        let deadline = Instant::now() + timeout;
        let timeout_secs = timeout.as_secs();
        let mut resp = tokio::time::timeout_at(
            deadline,
            run_geocode_with_cache(
                client,
                &req,
                self.config.geocode_base_url.as_deref(),
                self.config.allow_nominatim_fallback,
                &self.geocode_cache,
                &self.geocode_permits,
                deadline,
                timeout_secs,
                &ctx.ct,
            ),
        )
        .await
        .map_err(|_| format!("geocoding timed out after {timeout_secs} s"))??;

        let cached_segments = if !resp.results.is_empty() {
            let segments = Arc::clone(self.routes.segments());
            match self
                .run_metadata(&ctx, move |_job| Ok(segments.list_segments_cached()))
                .await
            {
                Ok((tiles, Some(_rev))) => Some(tiles),
                Ok((_, None)) => None,
                Err(err) => {
                    tracing::debug!(error = %err, "failed listing segments for geocode annotation");
                    None
                }
            }
        } else {
            None
        };
        let bias = match (req.bias_lon, req.bias_lat) {
            (Some(lon), Some(lat)) => Some(RawCoord::from_lon_lat(lon, lat)),
            _ => None,
        };
        if cached_segments.is_some() || bias.is_some() {
            for hit in &mut resp.results {
                if let Some(tiles) = cached_segments.as_deref() {
                    hit.in_installed_segments = Some(tiles.iter().any(|t| {
                        hit.lon >= f64::from(t.lon_min)
                            && hit.lon < f64::from(t.lon_max)
                            && hit.lat >= f64::from(t.lat_min)
                            && hit.lat < f64::from(t.lat_max)
                    }));
                }
                if let Some(bias_coord) = bias {
                    let pos = RawCoord::from_lon_lat(hit.lon, hit.lat);
                    let km = brouter_util::geo::distance(
                        bias_coord.ilon,
                        bias_coord.ilat,
                        pos.ilon,
                        pos.ilat,
                    ) / 1000.0;
                    hit.distance_from_bias_km = Some((km * 10.0).round() / 10.0);
                }
            }
        }
        Ok(Json(resp))
    }

    /// Computes a route and writes its GPX track atomically into the server's configured `--export-dir`.
    #[tool(
        name = "export_route_gpx",
        description = "Compute a route and write its GPX file directly into the server's configured --export-dir without dumping large GPX XML into chat context. Set overwrite=true to replace an existing file.",
        annotations(
            title = "Export Route to GPX File",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_route_gpx(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(req): Parameters<ExportRouteGpxRequest>,
    ) -> Result<Json<ExportRouteGpxResponse>, String> {
        if self.config.export_dir.is_none() {
            return Err(
                "GPX file export is disabled; start the server with --export-dir <DIR>".to_owned(),
            );
        }
        validate_export_filename(&req.filename)?;
        if let Some(ref tn) = req.track_name {
            let len = tn.chars().count();
            if len == 0 || len > 120 {
                return Err("track_name must be between 1 and 120 characters".to_owned());
            }
        }
        let routing_req = Self::prepare_point_to_point_request(
            "export_route_gpx",
            &req.route,
            OutputFormat::Gpx,
            false,
            req.track_name,
        )?;
        let has_polylines = !req.route.nogo_polylines.is_empty();

        let config = Arc::clone(&self.config);
        let class = classify_route_request(&routing_req);
        let has_heading = routing_req.heading.is_some();
        let route = req.route;
        let filename = req.filename;
        let overwrite = req.overwrite;

        let started = Instant::now();
        // Pin export_dir and pre-check destination once before running expensive routing.
        let precheck_config = Arc::clone(&config);
        let precheck_filename = filename.clone();
        let pinned = self
            .run_on(
                &self.metadata_workers,
                &ctx,
                class,
                self.routes.job_limits(Duration::ZERO),
                move |_job| {
                    let export_dir = precheck_config.export_dir.as_deref().ok_or_else(|| {
                        "GPX file export is disabled; start the server with --export-dir <DIR>"
                            .to_owned()
                    })?;
                    Self::pin_and_precheck_export_dir(export_dir, &precheck_filename, overwrite)
                },
            )
            .await?;

        let (routed, _) = self
            .routes
            .route_async(
                class,
                self.routes.job_limits(started.elapsed()),
                ctx.ct.cancelled(),
                &route.profile,
                &route.profile_overrides,
                &routing_req,
            )
            .await
            .map_err(|e| e.to_string())?
            .map_err(route_error_message)?;
        let output = routed.output;
        let limits = self.routes.job_limits(started.elapsed());

        let resp = self
            .run_on(&self.metadata_workers, &ctx, class, limits, move |job| {
                let track = output
                    .track
                    .as_ref()
                    .ok_or_else(|| "routing engine returned no track".to_owned())?;
                let gpx_text = if output.formatted.starts_with("<?xml") {
                    output.formatted
                } else {
                    format_track(track, OutputFormat::Gpx)
                };

                // Pre-compute response metadata before entering the commit phase
                let bbox = track_bbox(track);
                let ui_permalink = build_ui_permalink(
                    config.ui_base_url.as_deref(),
                    &route.waypoints,
                    &route.nogos,
                    &route.nogo_polygons,
                    &route.profile,
                    &route.profile_overrides,
                    route.alternative_idx,
                    has_heading,
                    has_polylines,
                    bbox.as_ref(),
                );
                let distance_m = track.distance;
                let distance_km = round_distance_km(distance_m);
                let filtered_ascend_m = track.ascend;
                let total_time_s = track.total_seconds();
                let bytes_written = gpx_text.len();

                let saved_path = Self::write_gpx_atomic(
                    pinned,
                    &filename,
                    gpx_text.as_bytes(),
                    overwrite,
                    job.gate(),
                )?;
                Ok(ExportRouteGpxResponse {
                    path: saved_path.display().to_string(),
                    filename,
                    bytes_written,
                    profile: route.profile,
                    alternative_idx: route.alternative_idx,
                    distance_m,
                    distance_km,
                    filtered_ascend_m,
                    total_time_s,
                    ui_permalink,
                })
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
                "BRouter Rust outdoor & road routing MCP server. Use `geocode` to resolve place names to coordinates (when online), `list_segments` to see installed geographic coverage, and `list_profiles` to inspect available .brf profiles and tunable %param% overrides before calling `plan_route`, `plan_roundtrip`, `get_point_info`, or `export_route_gpx`.",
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
        if self.config.openapi_yaml.is_some() {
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

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let templates = vec![
            ResourceTemplate::new("brouter://profiles/{name}", "profile-source")
                .with_title("Routing Profile Source (.brf)")
                .with_description(
                    "Raw .brf script source for a named routing profile (e.g. brouter://profiles/trekking).",
                )
                .with_mime_type("text/plain"),
        ];
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        match uri.as_str() {
            "brouter://profiles" => {
                let profiles = Arc::clone(self.routes.profiles());
                let json = self
                    .run_metadata(&context, move |_job| {
                        let list = profiles.list_profiles().map_err(|e| {
                            tracing::error!(error = %e, "failed reading profiles resource");
                            "internal error reading profiles".to_owned()
                        })?;
                        let list: Vec<ProfileInfo> = list.iter().map(Into::into).collect();
                        serde_json::to_string(&list).map_err(|e| {
                            tracing::error!(error = %e, "failed serializing profiles resource");
                            "internal error serializing profiles".to_owned()
                        })
                    })
                    .await
                    .map_err(|e| McpError::internal_error(e, None))?;
                Ok(text_resource(uri, "application/json", json))
            }
            "brouter://segments" => {
                let segments = Arc::clone(self.routes.segments());
                let json = self
                    .run_metadata(&context, move |_job| {
                        let tiles: Vec<SegmentTileInfo> = segments
                            .list_segments()
                            .into_iter()
                            .map(Into::into)
                            .collect();
                        serde_json::to_string(&tiles).map_err(|e| {
                            tracing::error!(error = %e, "failed serializing segments resource");
                            "internal error serializing segments".to_owned()
                        })
                    })
                    .await
                    .map_err(|e| McpError::internal_error(e, None))?;
                Ok(text_resource(uri, "application/json", json))
            }
            "brouter://openapi" => {
                let Some(yaml) = &self.config.openapi_yaml else {
                    return Err(McpError::resource_not_found(
                        "OpenAPI specification is not configured",
                        None,
                    ));
                };
                Ok(text_resource(uri, "application/yaml", yaml.clone()))
            }
            _ => {
                if let Some(raw_name) = uri.strip_prefix("brouter://profiles/") {
                    let name = raw_name.trim();
                    if name.is_empty() {
                        return Err(McpError::resource_not_found(
                            format!("profile name must not be empty in URI: {uri}"),
                            None,
                        ));
                    }
                    let profiles = Arc::clone(self.routes.profiles());
                    let name_owned = name.to_owned();
                    let result = self
                        .run_metadata(&context, move |_job| Ok(profiles.read_source(&name_owned)))
                        .await
                        .map_err(|e| McpError::internal_error(e, None))?;
                    let source = result.map_err(|e| match e {
                        ProfileStoreError::NotFound(_) => {
                            McpError::resource_not_found(e.to_string(), None)
                        }
                        ProfileStoreError::InvalidName(_) => {
                            McpError::invalid_params(e.to_string(), None)
                        }
                        other => McpError::internal_error(other.to_string(), None),
                    })?;
                    Ok(text_resource(uri, "text/plain", source))
                } else {
                    Err(McpError::resource_not_found(
                        format!("unknown resource URI: {uri}"),
                        None,
                    ))
                }
            }
        }
    }
}

fn text_resource(uri: String, mime_type: &str, text: String) -> ReadResourceResponse {
    ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
        uri,
        mime_type: Some(mime_type.to_owned()),
        text,
        meta: None,
    }])
    .into()
}

/// Runs [`BrouterMcpServer`] over standard input/output (MCP stdio transport) until EOF.
pub async fn serve_stdio(
    server: BrouterMcpServer,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = server.serve(rmcp::transport::stdio()).await?;
    let _ = service.waiting().await?;
    Ok(())
}

/// Builds a Tower/Axum-compatible Streamable HTTP MCP service backed by [`BrouterMcpServer`].
pub fn streamable_http_service(
    server: BrouterMcpServer,
    config: StreamableHttpServerConfig,
) -> StreamableHttpService<BrouterMcpServer, LocalSessionManager> {
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// MCP clients see routing cancellation as a routing outcome, not a tool failure.
/// Actionable routing and profile failures include a brief self-correction hint.
fn route_error_message(err: RouteError) -> String {
    match err {
        RouteError::Routing(RoutingError::Cancelled) => "routing cancelled".to_owned(),
        RouteError::Routing(RoutingError::WaypointNotMapped(_)) => format!(
            "{err}. Call list_segments to check tile coverage, or move the waypoint closer to a road (geocode can help)."
        ),
        RouteError::Routing(RoutingError::MapAccess(MapAccessError::DatafileNotFound(_))) => {
            format!("{err}. Call list_segments to check installed tile coverage.")
        }
        RouteError::Routing(RoutingError::WaypointInNogo(_)) => format!(
            "{err}. Remove, shrink, or add a finite penalty weight to overlapping nogos/nogo_polygons, or move the waypoint."
        ),
        RouteError::Routing(RoutingError::NoTrackFound(_)) => format!(
            "{err}. Start and end may be disconnected for this profile or blocked by hard nogos; try get_point_info, another profile, or soft nogo weights."
        ),
        RouteError::Profile(ProfileStoreError::NotFound(_)) => {
            format!("{err}. Call list_profiles to see available profile names.")
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_expressions::CompiledProfile;
    use brouter_mapaccess::{OsmFile, PhysicalFile, SegmentBounds, SegmentReader};
    use brouter_service::ProfileSummary;
    use rmcp::model::{CallToolRequestParams, ResourceContents};

    fn open_gate() -> CommitGate {
        CommitGate::new(
            Arc::default(),
            std::time::Instant::now() + Duration::from_secs(60),
        )
    }

    #[derive(Debug, Default)]
    struct CountingProfileRepo {
        validate_calls: AtomicU64,
        upload_calls: AtomicU64,
        compiled_calls: AtomicU64,
    }

    impl ProfileRepository for CountingProfileRepo {
        fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
            Ok(Vec::new())
        }

        fn read_source(&self, _name: &str) -> Result<String, ProfileStoreError> {
            Err(ProfileStoreError::NotFound("none".into()))
        }

        fn get_compiled(
            &self,
            _name: &str,
            _overrides: &HashMap<String, String>,
        ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
            self.compiled_calls.fetch_add(1, Ordering::SeqCst);
            Err(ProfileStoreError::NotFound("should not route".into()))
        }

        fn validate_source(&self, _source: &str) -> Result<ProfileSummary, ProfileStoreError> {
            self.validate_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ProfileSummary {
                name: "validation".into(),
                model: "StdModel".into(),
                valid_for_bikes: true,
                valid_for_cars: false,
                valid_for_foot: false,
                params: Vec::new(),
            })
        }

        fn save_custom(
            &self,
            _existing_id: Option<&str>,
            _source: &str,
            _before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
        ) -> Result<(String, ProfileSummary), ProfileStoreError> {
            self.upload_calls.fetch_add(1, Ordering::SeqCst);
            Ok((
                "custom_test_1".into(),
                ProfileSummary {
                    name: "custom_test_1".into(),
                    model: "StdModel".into(),
                    valid_for_bikes: true,
                    valid_for_cars: false,
                    valid_for_foot: false,
                    params: Vec::new(),
                },
            ))
        }
    }

    #[derive(Debug)]
    struct EmptySegmentSource;

    impl SegmentSource for EmptySegmentSource {
        fn open_segment(
            &self,
            _base_name: &str,
        ) -> brouter_mapaccess::Result<Option<Arc<dyn SegmentReader>>> {
            Ok(None)
        }
        fn list_segments(&self) -> Vec<SegmentBounds> {
            Vec::new()
        }
        fn open_physical_file(
            &self,
            _base_name: &str,
            _expected_lookup_version: Option<i16>,
        ) -> brouter_mapaccess::Result<Option<Arc<PhysicalFile>>> {
            Ok(None)
        }
        fn open_osm_file(
            &self,
            _lon_degree: i32,
            _lat_degree: i32,
            _expected_lookup_version: Option<i16>,
        ) -> brouter_mapaccess::Result<Option<Arc<OsmFile>>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn validate_profile_save_compiles_once_and_export_prechecks_existing_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let export_dir = std::env::temp_dir().join(format!(
            "brouter_mcp_precheck_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&export_dir).unwrap();
        fs::write(export_dir.join("exists.gpx"), b"<gpx/>").unwrap();

        let repo = Arc::new(CountingProfileRepo::default());
        let server = BrouterMcpServer::new(
            Arc::new(EmptySegmentSource),
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            McpConfig {
                export_dir: Some(export_dir.clone()),
                offline: true,
                ..McpConfig::default()
            },
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();

        // 1. validate_profile(save=true) must call save_custom ONCE without validate_source
        let save_res = client
            .call_tool(
                CallToolRequestParams::new("validate_profile").with_arguments(
                    serde_json::json!({
                        "source": "---context:way\nassign costfactor 1.0\n",
                        "save": true
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await
            .unwrap();
        assert_ne!(save_res.is_error, Some(true));
        assert_eq!(repo.validate_calls.load(Ordering::SeqCst), 0);
        assert_eq!(repo.upload_calls.load(Ordering::SeqCst), 1);

        // 2. export_route_gpx(overwrite=false) rejects existing file BEFORE compiling/routing
        let exp_res = client
            .call_tool(
                CallToolRequestParams::new("export_route_gpx").with_arguments(
                    serde_json::json!({
                        "waypoints": [
                            {"lon": 8.72, "lat": 50.00},
                            {"lon": 8.73, "lat": 50.01}
                        ],
                        "filename": "exists.gpx",
                        "overwrite": false
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await
            .unwrap();
        assert_eq!(exp_res.is_error, Some(true));
        assert_eq!(repo.compiled_calls.load(Ordering::SeqCst), 0);

        // 3. brouter://segments resource works
        let segs = client
            .read_resource(ReadResourceRequestParams::new("brouter://segments"))
            .await
            .unwrap();
        assert!(matches!(
            segs.contents[0],
            ResourceContents::TextResourceContents { .. }
        ));

        client.cancel().await.unwrap();
        let _ = server_task.await;
        let _ = fs::remove_dir_all(&export_dir);
    }

    #[derive(Debug)]
    struct BlockingProfileRepo {
        started: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl ProfileRepository for BlockingProfileRepo {
        fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
            Ok(vec![ProfileSummary {
                name: "trekking".into(),
                model: "StdModel".into(),
                valid_for_bikes: true,
                valid_for_cars: false,
                valid_for_foot: false,
                params: Vec::new(),
            }])
        }

        fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
            Ok(format!("---context:global\n# {name}\n"))
        }

        fn get_compiled(
            &self,
            _name: &str,
            _overrides: &HashMap<String, String>,
        ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
            {
                let (lock, cvar) = &*self.started;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            {
                let (lock, cvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cvar.wait(released).unwrap();
                }
            }
            Err(ProfileStoreError::NotFound("released".into()))
        }

        fn validate_source(&self, _source: &str) -> Result<ProfileSummary, ProfileStoreError> {
            Err(ProfileStoreError::NotFound("unused".into()))
        }

        fn save_custom(
            &self,
            _existing_id: Option<&str>,
            _source: &str,
            _before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
        ) -> Result<(String, ProfileSummary), ProfileStoreError> {
            Err(ProfileStoreError::NotFound("unused".into()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_server_answers_before_the_time_limit() {
        let workers = WorkerPool::from_semaphore_with_express(Arc::new(Semaphore::new(0)), 0);
        let repo = Arc::new(CountingProfileRepo::default());
        let server = BrouterMcpServer::with_routes(
            RouteService::new(
                Arc::new(EmptySegmentSource),
                repo as Arc<dyn ProfileRepository>,
                workers,
                Duration::from_secs(60),
            ),
            McpConfig::default(),
        );
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();

        let waypoints = serde_json::json!([{"lon": 8.7, "lat": 50.0}, {"lon": 8.8, "lat": 50.1}]);
        let calls = [
            ("plan_route", serde_json::json!({"waypoints": waypoints})),
            ("validate_profile", serde_json::json!({"source": "---context:way"})),
        ];
        for (tool, arguments) in calls {
            let started = Instant::now();
            let call = CallToolRequestParams::new(tool)
                .with_arguments(arguments.as_object().unwrap().clone());
            let answer = client.call_tool(call).await.unwrap();
            assert_eq!(answer.is_error, Some(true));
            let text = format!("{answer:?}");
            assert!(text.contains("no worker became available"), "{tool}: {text}");
            assert_eq!(started.elapsed().as_secs(), 15, "{tool}");
        }
        client.cancel().await.unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn metadata_discovery_does_not_stall_behind_saturated_routing_semaphore() {
        let started = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let repo = Arc::new(BlockingProfileRepo {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let server = BrouterMcpServer::new(
            Arc::new(EmptySegmentSource),
            repo as Arc<dyn ProfileRepository>,
            McpConfig {
                max_concurrency: 1,
                timeout: Duration::from_secs(10),
                offline: true,
                ..McpConfig::default()
            },
        );
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = Arc::new(().serve(client_io).await.unwrap());

        // Saturate the single routing permit
        let c_route = Arc::clone(&client);
        let route_task = tokio::spawn(async move {
            c_route
                .call_tool(
                    CallToolRequestParams::new("plan_route").with_arguments(
                        serde_json::json!({
                            "waypoints": [
                                {"lon": 8.72, "lat": 50.00},
                                {"lon": 8.73, "lat": 50.01}
                            ]
                        })
                        .as_object()
                        .unwrap()
                        .clone(),
                    ),
                )
                .await
        });

        // Wait until routing worker holds the sole routing permit
        tokio::task::spawn_blocking(move || {
            let (lock, cvar) = &*started;
            let mut s = lock.lock().unwrap();
            while !*s {
                s = cvar.wait(s).unwrap();
            }
        })
        .await
        .unwrap();

        // All lightweight discovery tools and resources must succeed promptly while routing is blocked
        let profs = tokio::time::timeout(
            Duration::from_secs(2),
            client.call_tool(CallToolRequestParams::new("list_profiles")),
        )
        .await
        .expect("list_profiles must not stall behind routing")
        .unwrap();
        assert_ne!(profs.is_error, Some(true));

        let src = tokio::time::timeout(
            Duration::from_secs(2),
            client.call_tool(
                CallToolRequestParams::new("get_profile_source").with_arguments(
                    serde_json::json!({"name": "trekking"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            ),
        )
        .await
        .expect("get_profile_source must not stall behind routing")
        .unwrap();
        assert_ne!(src.is_error, Some(true));

        let segs = tokio::time::timeout(
            Duration::from_secs(2),
            client.call_tool(CallToolRequestParams::new("list_segments")),
        )
        .await
        .expect("list_segments must not stall behind routing")
        .unwrap();
        assert_ne!(segs.is_error, Some(true));

        let prof_res = tokio::time::timeout(
            Duration::from_secs(2),
            client.read_resource(ReadResourceRequestParams::new("brouter://profiles")),
        )
        .await
        .expect("brouter://profiles must not stall behind routing")
        .unwrap();
        match &prof_res.contents[0] {
            ResourceContents::TextResourceContents { text, .. } => {
                assert!(!text.contains('\n'), "expected compact JSON, got: {text}");
                let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(parsed.as_array().unwrap().len(), 1);
            }
            other => panic!("unexpected resource content: {other:?}"),
        }

        let seg_res = tokio::time::timeout(
            Duration::from_secs(2),
            client.read_resource(ReadResourceRequestParams::new("brouter://segments")),
        )
        .await
        .expect("brouter://segments must not stall behind routing")
        .unwrap();
        match &seg_res.contents[0] {
            ResourceContents::TextResourceContents { text, .. } => {
                assert!(!text.contains('\n'), "expected compact JSON, got: {text}");
                let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
                assert!(parsed.is_array());
            }
            other => panic!("unexpected resource content: {other:?}"),
        }

        // Release blocked routing task and clean up
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let _ = route_task.await;
        Arc::try_unwrap(client).ok().unwrap().cancel().await.unwrap();
        let _ = server_task.await;
    }

    #[test]
    fn export_toctou_checks_pin_dir_and_clean_up_temp_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let export_dir =
            std::env::temp_dir().join(format!("brouter_mcp_toctou_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&export_dir).unwrap();

        // 1. Directory destination rejected at pre-check
        fs::create_dir(export_dir.join("dir.gpx")).unwrap();
        let err = BrouterMcpServer::pin_and_precheck_export_dir(&export_dir, "dir.gpx", true)
            .err()
            .expect("directory destination must fail");
        assert!(err.contains("not a regular file"), "got: {err}");

        // 2. Raced destination created after pin_and_precheck fails atomically on overwrite=false
        //    and leaves no temporary files behind
        let pinned =
            BrouterMcpServer::pin_and_precheck_export_dir(&export_dir, "race.gpx", false).unwrap();
        fs::write(export_dir.join("race.gpx"), b"original").unwrap();
        let err = BrouterMcpServer::write_gpx_atomic(
            pinned,
            "race.gpx",
            b"new",
            false,
            &open_gate(),
        )
        .unwrap_err();
        assert!(err.contains("already exists"), "got: {err}");
        assert_eq!(fs::read(export_dir.join("race.gpx")).unwrap(), b"original");
        let leftovers: Vec<_> = fs::read_dir(&export_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".brouter_export."))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        // 3. Symlink created after pin_and_precheck is rejected even with overwrite=true
        #[cfg(unix)]
        {
            let target = export_dir.join("victim.txt");
            fs::write(&target, b"safe").unwrap();
            let pinned =
                BrouterMcpServer::pin_and_precheck_export_dir(&export_dir, "sym.gpx", true)
                    .unwrap();
            std::os::unix::fs::symlink(&target, export_dir.join("sym.gpx")).unwrap();
            let err = BrouterMcpServer::write_gpx_atomic(
                pinned,
                "sym.gpx",
                b"<gpx/>",
                true,
                &open_gate(),
            )
            .unwrap_err();
            assert!(err.contains("symlink"), "got: {err}");
            assert_eq!(fs::read(&target).unwrap(), b"safe");

            // 4. Directory replacement detected by verify_pinned_dir
            let sub = export_dir.join("pinned_sub");
            fs::create_dir(&sub).unwrap();
            let pinned_sub =
                BrouterMcpServer::pin_and_precheck_export_dir(&sub, "ok.gpx", false).unwrap();
            fs::remove_dir(&sub).unwrap();
            fs::create_dir(&sub).unwrap();
            let err = BrouterMcpServer::verify_pinned_dir(
                &pinned_sub.canonical_dir,
                pinned_sub.expected_id,
            )
            .unwrap_err();
            assert!(err.contains("replaced concurrently"), "got: {err}");
        }

        let _ = fs::remove_dir_all(&export_dir);
    }

    #[test]
    fn route_error_message_includes_actionable_hints_and_keeps_cancelled_concise() {
        assert_eq!(
            route_error_message(RouteError::Routing(RoutingError::Cancelled)),
            "routing cancelled"
        );
        let unmapped = route_error_message(RouteError::Routing(RoutingError::WaypointNotMapped(
            "from".into(),
        )));
        assert!(unmapped.contains(". Call list_segments"), "got: {unmapped}");
        assert!(unmapped.contains("geocode"), "got: {unmapped}");
        assert!(!unmapped.contains("get_point_info"), "got: {unmapped}");

        let missing_tile = route_error_message(RouteError::Routing(RoutingError::MapAccess(
            MapAccessError::DatafileNotFound("E0_N0.rd5".into()),
        )));
        assert!(
            missing_tile.contains(". Call list_segments"),
            "got: {missing_tile}"
        );

        let nogo = route_error_message(RouteError::Routing(RoutingError::WaypointInNogo(
            "to".into(),
        )));
        assert!(nogo.contains(". Remove,"), "got: {nogo}");
        assert!(nogo.contains("nogo_polygons"), "got: {nogo}");

        let notrack = route_error_message(RouteError::Routing(RoutingError::NoTrackFound(
            "disconnected".into(),
        )));
        assert!(notrack.contains(". Start"), "got: {notrack}");
        assert!(notrack.contains("get_point_info"), "got: {notrack}");
        assert!(notrack.contains("soft nogo"), "got: {notrack}");

        let missing_profile = route_error_message(RouteError::Profile(ProfileStoreError::NotFound(
            "bogus".into(),
        )));
        assert!(
            missing_profile.contains(". Call list_profiles"),
            "got: {missing_profile}"
        );
    }

    #[tokio::test]
    async fn profile_resource_template_and_geocode_annotations() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[derive(Debug)]
        struct ColdTileSegmentSource {
            tiles: Arc<[SegmentBounds]>,
        }

        impl SegmentSource for ColdTileSegmentSource {
            fn open_segment(
                &self,
                _base_name: &str,
            ) -> brouter_mapaccess::Result<Option<Arc<dyn SegmentReader>>> {
                Ok(None)
            }
            fn list_segments(&self) -> Vec<SegmentBounds> {
                self.tiles.to_vec()
            }
            fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
                // Simulate cold/expired cache
                None
            }
            fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
                (Arc::clone(&self.tiles), Some(1))
            }
            fn open_physical_file(
                &self,
                _base_name: &str,
                _expected_lookup_version: Option<i16>,
            ) -> brouter_mapaccess::Result<Option<Arc<PhysicalFile>>> {
                Ok(None)
            }
            fn open_osm_file(
                &self,
                _lon_degree: i32,
                _lat_degree: i32,
                _expected_lookup_version: Option<i16>,
            ) -> brouter_mapaccess::Result<Option<Arc<OsmFile>>> {
                Ok(None)
            }
        }

        #[derive(Debug)]
        struct NamedProfileRepo;
        impl ProfileRepository for NamedProfileRepo {
            fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
                Ok(Vec::new())
            }
            fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
                if name.contains("..") || name.contains('/') || name.contains('%') {
                    return Err(ProfileStoreError::InvalidName(name.to_owned()));
                }
                if name == "trekking" {
                    Ok("---context:global\n# trekking\n".to_owned())
                } else {
                    Err(ProfileStoreError::NotFound(format!("unknown profile: {name}")))
                }
            }
            fn get_compiled(
                &self,
                _name: &str,
                _overrides: &HashMap<String, String>,
            ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
                Err(ProfileStoreError::NotFound("unused".into()))
            }
            fn validate_source(&self, _source: &str) -> Result<ProfileSummary, ProfileStoreError> {
                Err(ProfileStoreError::NotFound("unused".into()))
            }
            fn save_custom(
                &self,
                _existing_id: Option<&str>,
                _source: &str,
                _before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
            ) -> Result<(String, ProfileSummary), ProfileStoreError> {
                Err(ProfileStoreError::NotFound("unused".into()))
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let photon_srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"type":"FeatureCollection","features":[
                {"type":"Feature","geometry":{"type":"Point","coordinates":[8.70,50.00]},"properties":{"name":"Inside","district":"Sprendlingen","postcode":"63303"}},
                {"type":"Feature","geometry":{"type":"Point","coordinates":[10.00,50.00]},"properties":{"name":"OnUpperLonBoundary"}}
            ]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let tiles = Arc::from([SegmentBounds {
            name: "E5_N50".into(),
            lon_min: 5,
            lat_min: 50,
            lon_max: 10,
            lat_max: 55,
            size_bytes: 1024,
        }]);
        let server = BrouterMcpServer::new(
            Arc::new(ColdTileSegmentSource { tiles }),
            Arc::new(NamedProfileRepo),
            McpConfig {
                geocode_base_url: Some(format!("http://{addr}/api")),
                ..McpConfig::default()
            },
        );
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();

        // 1. list_resource_templates exposes brouter://profiles/{name}
        let templates = client.list_resource_templates(None).await.unwrap();
        let tmpl = templates
            .resource_templates
            .iter()
            .find(|t| t.uri_template == "brouter://profiles/{name}")
            .expect("missing brouter://profiles/{name} template");
        assert_eq!(tmpl.mime_type.as_deref(), Some("text/plain"));

        // 2. read_resource serves raw .brf source and rejects unknown profiles with resource_not_found
        let res = client
            .read_resource(ReadResourceRequestParams::new("brouter://profiles/trekking"))
            .await
            .unwrap();
        match &res.contents[0] {
            ResourceContents::TextResourceContents {
                mime_type, text, ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("text/plain"));
                assert!(text.contains("# trekking"));
            }
            other => panic!("expected text resource, got {other:?}"),
        }
        let err = client
            .read_resource(ReadResourceRequestParams::new("brouter://profiles/missing"))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("-32002") || format!("{err:?}").contains("unknown profile"), "got: {err:?}");

        for bad_uri in ["brouter://profiles/../x", "brouter://profiles/..%2Fx"] {
            let err = client
                .read_resource(ReadResourceRequestParams::new(bad_uri))
                .await
                .unwrap_err();
            assert!(
                format!("{err:?}").contains("-32602")
                    || format!("{err:?}").contains("invalid profile name"),
                "expected invalid_params for {bad_uri}, got: {err:?}"
            );
        }

        // get_profile_source includes list_profiles hint on unknown profile
        let missing_src = client
            .call_tool(
                CallToolRequestParams::new("get_profile_source").with_arguments(
                    serde_json::json!({ "name": "missing" })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap();
        assert_eq!(missing_src.is_error, Some(true));
        assert!(
            format!("{missing_src:?}").contains(". Call list_profiles"),
            "got: {missing_src:?}"
        );

        // 3. geocode populates in_installed_segments even on cold cache (half-open tile bounds) and distance_from_bias_km
        let geo = client
            .call_tool(
                CallToolRequestParams::new("geocode").with_arguments(
                    serde_json::json!({
                        "query": "Test",
                        "bias_lon": 8.70,
                        "bias_lat": 50.00
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await
            .unwrap();
        let sc = geo.structured_content.unwrap();
        assert_eq!(sc["results"][0]["district"], "Sprendlingen");
        assert_eq!(sc["results"][0]["postcode"], "63303");
        assert_eq!(sc["results"][0]["in_installed_segments"], true);
        assert_eq!(sc["results"][0]["distance_from_bias_km"], 0.0);
        assert_eq!(sc["results"][1]["in_installed_segments"], false);
        assert!(sc["results"][1]["distance_from_bias_km"].as_f64().unwrap() > 90.0);

        photon_srv.abort();
        client.cancel().await.unwrap();
        let _ = server_task.await;
    }
}

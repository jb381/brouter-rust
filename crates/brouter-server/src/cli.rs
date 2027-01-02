//! Unified `brouter` CLI subcommands (`serve`, `route`, `check`, `download`, `build-segments`, `diff`, `patch`, `mcp`, `healthcheck`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, TurnInstructionMode};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::rd5_diff::{apply_rd5_diff, diff_rd5};
use brouter_mapaccess::{
    FileSegmentReader, FileSegmentSource, PhysicalFile, SegmentReader, SegmentSource,
};
use brouter_mcp::{BrouterMcpServer, McpConfig, serve_stdio};
use brouter_service::{ProfileRepository, ProfileStore};
use clap::{Args, Parser, Subcommand};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::download::{
    DEFAULT_SEGMENTS_BASE_URL, DownloadError, DownloadOnDemandSegmentSource, DownloadOptions,
    DownloadOutcome, build_download_client, download_tile_with_options, parse_bbox_tiles,
    validate_tile_name,
};
use crate::http::{
    AppState, McpHttpConfig, OPENAPI_YAML, RouterOptions, build_router_with_options,
};
use crate::params::parse_lonlats;

#[derive(Debug, Parser)]
#[command(
    name = "brouter",
    version = env!("BROUTER_CLI_VERSION"),
    about = "BRouter Rust routing engine, HTTP server, and segment compiler"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// Shared runtime flags for `brouter serve` and `brouter mcp`.
#[derive(Debug, Args)]
pub struct CommonRuntimeArgs {
    /// Directory containing 5°×5° `.rd5` segment files
    #[arg(long)]
    pub segments: PathBuf,
    /// Directory containing `.brf` profiles and `lookups.dat`
    #[arg(long)]
    pub profiles: PathBuf,
    /// Explicit path to `lookups.dat` (defaults to `<profiles>/lookups.dat`)
    #[arg(long)]
    pub lookups: Option<PathBuf>,
    /// Optional directory for uploaded or saved custom profiles
    #[arg(long)]
    pub custom_profiles: Option<PathBuf>,
    /// Optional directory for shared profiles
    #[arg(long)]
    pub shared_profiles: Option<PathBuf>,
    /// Optional base URL of a running BRouter Web UI (e.g. `http://127.0.0.1:17777`) for clickable MCP route permalinks
    #[arg(long)]
    pub ui_url: Option<String>,
    /// Max concurrent routing requests/tasks
    #[arg(long, default_value_t = 4)]
    pub threads: usize,
    /// Extra permits reserved for short routes that run while all normal workers are busy (0 disables)
    #[arg(long, default_value_t = 1)]
    pub express_permits: usize,
    /// Max routing time per request/call in seconds
    #[arg(long, default_value_t = 60)]
    pub timeout_secs: u64,
    /// Cross-request cache budget for decoded 1/32° map tiles in MiB (0 disables)
    #[arg(long, default_value_t = 128)]
    pub tile_cache_mb: usize,
    /// Cross-request cache budget for finished routes and alternative references in MiB
    /// (0 disables; also reads BROUTER_ROUTE_CACHE_MB when omitted; segment listings are
    /// cached for 30 s and stamps checked at most once per second, so new tiles appear
    /// within 30 s and replaced files invalidate within 1 s)
    #[arg(long)]
    pub route_cache_mb: Option<usize>,
    /// Optional directory where MCP `export_route_gpx` is allowed to write `.gpx` files
    #[arg(long)]
    pub export_dir: Option<PathBuf>,
    /// Disable outbound network calls (such as MCP `geocode`)
    #[arg(long, default_value_t = false)]
    pub offline: bool,
    /// Opt-in rate-limited public Nominatim fallback for MCP `geocode` when Photon fails
    #[arg(long, default_value_t = false)]
    pub allow_nominatim_fallback: bool,
    /// Automatically download missing 5°×5° `.rd5` tiles on demand with CRC32 verification
    #[arg(long, default_value_t = false)]
    pub auto_download: bool,
    /// Base URL for `--auto-download` `.rd5` segment mirror
    #[arg(long, default_value = DEFAULT_SEGMENTS_BASE_URL)]
    pub segments_base_url: String,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the HTTP routing server (compatible with brouter-web & optional built-in Leptos UI)
    Serve {
        #[command(flatten)]
        runtime: CommonRuntimeArgs,
        /// Optional built Leptos UI `dist/` directory to serve at `/`
        #[arg(long)]
        ui_dir: Option<PathBuf>,
        /// Address to bind HTTP listener on
        #[arg(long, default_value = "127.0.0.1:17777")]
        bind: SocketAddr,
        /// Use RFC 7946 `application/geo+json` instead of legacy `application/vnd.geo+json`
        #[arg(long, default_value_t = false)]
        rfc_mime_type: bool,
        /// Disable the embedded Streamable HTTP `/mcp` endpoint
        #[arg(long, default_value_t = false)]
        no_mcp: bool,
        /// Run Streamable HTTP `/mcp` in stateless JSON-response mode (for Cloud Run / multi-instance hosting)
        #[arg(long, default_value_t = false)]
        mcp_stateless: bool,
        /// Additional allowed `Host` values for `/mcp` DNS-rebinding protection (repeatable; non-loopback hosts require `--mcp-bearer-token`)
        #[arg(long = "mcp-allowed-host")]
        mcp_allowed_hosts: Vec<String>,
        /// Additional allowed browser `Origin` patterns for `/mcp` (repeatable, e.g. `https://app.example.com`)
        #[arg(long = "mcp-allowed-origin")]
        mcp_allowed_origins: Vec<String>,
        /// Optional Bearer token required on `/mcp` (`Authorization: Bearer <token>`; also reads `BROUTER_MCP_TOKEN`)
        #[arg(long)]
        mcp_bearer_token: Option<String>,
        /// Opt in to standard `Server-Timing` response headers on `/brouter` responses
        #[arg(long, default_value_t = false)]
        timing_headers: bool,
    },

    /// Compute a single route from the command line
    Route {
        /// Directory containing `.rd5` segments
        #[arg(long)]
        segments: PathBuf,
        /// Path to `.brf` profile
        #[arg(long)]
        profile: PathBuf,
        /// Path to `lookups.dat` (defaults to sibling of `--profile`)
        #[arg(long)]
        lookups: Option<PathBuf>,
        /// Waypoints as `lon,lat|lon,lat|...`
        #[arg(long)]
        lonlats: String,
        /// Output format (`gpx`, `geojson`, `kml`, `csv`)
        #[arg(long, default_value = "gpx")]
        format: String,
        /// Alternative route index (`0..=3`)
        #[arg(long, default_value_t = 0)]
        alternative_idx: u8,
        /// Turn instruction mode (`0..=9`)
        #[arg(long)]
        timode: Option<i32>,
        /// Profile parameter overrides (`key=value`, repeatable)
        #[arg(long = "param")]
        params: Vec<String>,
        /// Optional output file path (prints to stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Verify CRC32 checksums and container structure of `.rd5` file(s)
    ///
    /// The default check streams the file in large chunks and verifies the top index/trailer,
    /// every 1°×1° sub-index CRC and offset bounds, and every micro-tile CRC32 without decoding
    /// payloads. It does not catch a micro-tile whose CRC32 is valid but whose encoded contents
    /// are malformed; use `--deep` for that.
    Check {
        /// Path to a single `.rd5` file or directory of `.rd5` files
        path: PathBuf,
        /// Also decode every micro-tile payload to validate its encoded contents (much slower)
        #[arg(long)]
        deep: bool,
    },

    /// Download and CRC32-verify 5°×5° `.rd5` routing segments by tile name or bounding box
    Download {
        /// Target directory for downloaded `.rd5` segment files
        #[arg(short, long)]
        output: PathBuf,
        /// Base URL of `.rd5` tile mirror
        #[arg(long, default_value = DEFAULT_SEGMENTS_BASE_URL)]
        base_url: String,
        /// Bounding box `min_lon,min_lat,max_lon,max_lat` (WGS84 degrees)
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Re-download tiles even if they already exist in `--output`
        #[arg(long, default_value_t = false, conflicts_with = "update")]
        force: bool,
        /// Re-download existing tiles only when modified upstream (`If-Modified-Since`; copied files should preserve mtime)
        #[arg(long, default_value_t = false)]
        update: bool,
        /// Skip tiles that return HTTP 404/410 instead of failing (always enabled for `--bbox` tiles)
        #[arg(long, default_value_t = false)]
        ignore_missing: bool,
        /// Maximum concurrent tile downloads (clamped to 1..=16)
        #[arg(short = 'j', long, default_value_t = 6)]
        jobs: usize,
        /// Explicit 5°×5° tile names (e.g. `E5_N50`, `E10_N45`, `W5_S10.rd5`)
        tiles: Vec<String>,
    },

    /// Compile an OSM `.pbf` extract (+ optional DEM `.bef`/`.hgt`) into `.rd5` segments
    BuildSegments {
        /// Input OSM `.pbf` file
        #[arg(long)]
        pbf: PathBuf,
        /// Path to `lookups.dat`
        #[arg(long)]
        lookups: PathBuf,
        /// Filter profile keeping all routable ways (e.g. `all.brf`)
        #[arg(long)]
        filter_profile: PathBuf,
        /// Optional report profile for relation conflict detection (e.g. `trekking.brf`)
        #[arg(long)]
        report_profile: Option<PathBuf>,
        /// Optional soft-access check profile (e.g. `softaccess.brf`)
        #[arg(long)]
        check_profile: Option<PathBuf>,
        /// Optional DEM directory containing `srtm_XX_YY.bef` or `.hgt` tiles
        #[arg(long)]
        elevation_dir: Option<PathBuf>,
        /// Optional fallback DEM directory
        #[arg(long)]
        elevation_fallback_dir: Option<PathBuf>,
        /// Output directory for `.rd5` files
        #[arg(short, long)]
        output: PathBuf,
        /// Skip round-trip MicroCache decode cross-check for faster builds
        #[arg(long, default_value_t = false)]
        skip_check: bool,
    },

    /// Compute a `.df5` delta patch between two `.rd5` segment files
    Diff {
        old_rd5: PathBuf,
        new_rd5: PathBuf,
        out_df5: PathBuf,
    },

    /// Apply a `.df5` delta patch to a base `.rd5` file
    Patch {
        base_rd5: PathBuf,
        patch_df5: PathBuf,
        out_rd5: PathBuf,
    },

    /// Start the Model Context Protocol (MCP) server over stdio
    Mcp {
        #[command(flatten)]
        runtime: CommonRuntimeArgs,
    },

    /// Probe a running `brouter serve` HTTP endpoint and exit non-zero if unhealthy
    Healthcheck {
        /// Healthcheck URL to probe
        #[arg(long, default_value = "http://127.0.0.1:17777/api/version")]
        url: String,
        /// Request timeout in seconds
        #[arg(long, default_value_t = 4)]
        timeout_secs: u64,
    },
}

fn read_segment_file(path: &Path) -> brouter_mapaccess::Result<Arc<dyn SegmentReader>> {
    Ok(Arc::new(FileSegmentReader::open(path)?))
}

struct RuntimeResources {
    profiles: Arc<ProfileStore>,
    segments: Arc<dyn SegmentSource>,
}

fn route_cache_bytes(runtime: &CommonRuntimeArgs) -> usize {
    let mb = runtime
        .route_cache_mb
        .or_else(|| {
            std::env::var("BROUTER_ROUTE_CACHE_MB")
                .ok()
                .and_then(|raw| raw.trim().parse::<usize>().ok())
        })
        .unwrap_or(64);
    mb.saturating_mul(1024 * 1024)
}

fn init_runtime(
    runtime: &CommonRuntimeArgs,
) -> Result<RuntimeResources, Box<dyn std::error::Error>> {
    if runtime.offline && runtime.auto_download {
        return Err("--offline cannot be combined with --auto-download".into());
    }
    let lookups_path = runtime
        .lookups
        .clone()
        .unwrap_or_else(|| runtime.profiles.join("lookups.dat"));
    let profiles = Arc::new(ProfileStore::new(
        &lookups_path,
        &runtime.profiles,
        runtime.custom_profiles.clone(),
        runtime.shared_profiles.clone(),
    )?);
    let file_source = Arc::new(
        FileSegmentSource::new(&runtime.segments)
            .with_tile_cache_bytes(runtime.tile_cache_mb.saturating_mul(1024 * 1024)),
    );
    let segments: Arc<dyn SegmentSource> = if runtime.auto_download {
        Arc::new(DownloadOnDemandSegmentSource::new(
            file_source,
            runtime.segments_base_url.clone(),
            tokio::runtime::Handle::current(),
        )?)
    } else {
        file_source
    };
    Ok(RuntimeResources { profiles, segments })
}

pub async fn run_cli(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Serve {
            runtime,
            ui_dir,
            bind,
            rfc_mime_type,
            no_mcp,
            mcp_stateless,
            mcp_allowed_hosts,
            mcp_allowed_origins,
            mcp_bearer_token,
            timing_headers,
        } => {
            let RuntimeResources {
                profiles: store,
                segments: seg_source,
            } = init_runtime(&runtime)?;
            let route_cache_bytes = route_cache_bytes(&runtime);

            let mcp_ct = CancellationToken::new();
            let mcp = if no_mcp {
                None
            } else {
                let bearer_token = mcp_bearer_token
                    .or_else(|| std::env::var("BROUTER_MCP_TOKEN").ok())
                    .map(|t| t.trim().to_owned())
                    .filter(|t| !t.is_empty());

                let mut allowed_hosts = vec![
                    "localhost".to_owned(),
                    "127.0.0.1".to_owned(),
                    "::1".to_owned(),
                ];
                let mut has_non_loopback_host = false;
                if !bind.ip().is_unspecified() && !bind.ip().is_loopback() && bearer_token.is_some()
                {
                    let ip_str = bind.ip().to_string();
                    if !allowed_hosts.contains(&ip_str) {
                        allowed_hosts.push(ip_str);
                    }
                }
                for host in mcp_allowed_hosts {
                    let trimmed = host.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let host_only = trimmed
                        .strip_prefix('[')
                        .and_then(|s| s.split(']').next())
                        .unwrap_or_else(|| trimmed.split(':').next().unwrap_or(trimmed));
                    if !matches!(host_only, "localhost" | "127.0.0.1" | "::1") {
                        has_non_loopback_host = true;
                    }
                    if !allowed_hosts.iter().any(|h| h == trimmed) {
                        allowed_hosts.push(trimmed.to_owned());
                    }
                }
                if has_non_loopback_host && bearer_token.is_none() {
                    return Err(
                        "non-loopback --mcp-allowed-host requires --mcp-bearer-token (or BROUTER_MCP_TOKEN)"
                            .into(),
                    );
                }

                let mut allowed_origins = vec![
                    "http://localhost:*".to_owned(),
                    "http://127.0.0.1:*".to_owned(),
                    "http://[::1]:*".to_owned(),
                ];
                for origin in mcp_allowed_origins {
                    let trimmed = origin.trim();
                    if !trimmed.is_empty() && !allowed_origins.iter().any(|o| o == trimmed) {
                        allowed_origins.push(trimmed.to_owned());
                    }
                }

                if !bind.ip().is_loopback() && bearer_token.is_none() {
                    tracing::warn!(
                        %bind,
                        "binding /mcp on non-loopback address without --mcp-bearer-token (Host allowlist remains loopback-only unless --mcp-allowed-host and --mcp-bearer-token are set; pass --no-mcp to disable /mcp)"
                    );
                }

                let effective_ui_url = runtime
                    .ui_url
                    .or_else(|| ui_dir.as_ref().map(|_| format_ui_base_url(bind)));
                Some(McpHttpConfig {
                    allowed_hosts,
                    allowed_origins,
                    bearer_token,
                    ui_base_url: effective_ui_url,
                    export_dir: runtime.export_dir,
                    offline: runtime.offline,
                    geocode_base_url: None,
                    allow_nominatim_fallback: runtime.allow_nominatim_fallback,
                    stateless: mcp_stateless,
                    cancellation_token: mcp_ct.clone(),
                })
            };

            let state = AppState {
                segments: seg_source,
                profiles: store,
                concurrency: Arc::new(Semaphore::new(runtime.threads.max(1))),
                max_running_time: Duration::from_secs(runtime.timeout_secs.max(1)),
                route_cache_bytes,
                use_rfc_mime_type: rfc_mime_type,
                ui_dist_dir: ui_dir,
                mcp,
            };
            let shutdown_concurrency = Arc::clone(&state.concurrency);
            let app = build_router_with_options(
                state,
                RouterOptions {
                    timing_headers,
                    express_permits: Some(runtime.express_permits),
                },
            );
            let listener = tokio::net::TcpListener::bind(bind).await?;
            info!(
                %bind,
                mcp = !no_mcp,
                mcp_stateless,
                auto_download = runtime.auto_download,
                timing_headers,
                "BRouter HTTP server listening"
            );
            serve_http(
                listener,
                app,
                HTTP_HEADER_READ_TIMEOUT,
                SHUTDOWN_DRAIN_TIMEOUT,
                async move {
                    shutdown_signal().await;
                    mcp_ct.cancel();
                    shutdown_concurrency.close();
                },
            )
            .await?;
        }

        Commands::Route {
            segments,
            profile,
            lookups,
            lonlats,
            format,
            alternative_idx,
            timode,
            params,
            output,
        } => {
            let lookups_path = lookups.unwrap_or_else(|| {
                profile
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("lookups.dat")
            });
            let lookups_meta = Arc::new(LookupMetadata::from_file(&lookups_path)?);
            let mut overrides = HashMap::new();
            for kv in params {
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --param `{kv}`: expected key=value"))?;
                overrides.insert(k.to_owned(), v.to_owned());
            }
            let compiled = Arc::new(CompiledProfile::from_file(
                &profile,
                lookups_meta,
                &overrides,
            )?);
            let source = Arc::new(FileSegmentSource::new(&segments));
            let engine = RoutingEngine::new(source, compiled)
                .with_leg_helper(Arc::new(|| Some(Box::new(()))));

            let waypoints = parse_lonlats(&lonlats)?;
            let mut req = RoutingRequest::new(waypoints);
            req.format = OutputFormat::parse(&format);
            req.alternative_idx = alternative_idx.min(3);
            if let Some(ti) = timode {
                req.turn_instruction_mode = Some(TurnInstructionMode::from_code(ti));
            }

            let res = engine.route(&req)?;
            if let Some(out_path) = output {
                fs::write(&out_path, &res.formatted)?;
                info!(file = %out_path.display(), "wrote track");
            } else {
                print!("{}", res.formatted);
            }
        }

        Commands::Check { path, deep } => {
            let mut files = Vec::new();
            if path.is_dir() {
                for entry in fs::read_dir(&path)? {
                    let p = entry?.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("rd5") {
                        files.push(p);
                    }
                }
                files.sort();
            } else {
                files.push(path.clone());
            }
            if files.is_empty() {
                return Err(format!("no .rd5 files found in {}", path.display()).into());
            }
            for f in files {
                let pf = PhysicalFile::open(read_segment_file(&f)?, None)?;
                if deep {
                    pf.check_integrity()?;
                } else {
                    pf.check_integrity_fast()?;
                }
                println!("OK: {}", f.display());
            }
        }

        Commands::Download {
            output,
            base_url,
            bbox,
            force,
            update,
            ignore_missing,
            jobs,
            tiles,
        } => {
            let has_bbox = bbox.is_some();
            let mut requested: BTreeMap<String, bool> = BTreeMap::new();
            if let Some(b) = bbox {
                for tile in parse_bbox_tiles(&b)? {
                    requested.entry(tile).or_insert(true);
                }
            }
            for raw in tiles {
                requested.insert(validate_tile_name(&raw)?, ignore_missing);
            }
            if requested.is_empty() {
                return Err(
                    "specify at least one tile name (e.g. E10_N50) or --bbox min_lon,min_lat,max_lon,max_lat"
                        .into(),
                );
            }
            let client = build_download_client()?;
            let max_jobs = jobs.clamp(1, 16);
            let base_url = Arc::new(base_url);
            let output = Arc::new(output);
            let options = DownloadOptions {
                force,
                update,
                ..DownloadOptions::default()
            };
            let mut join_set = JoinSet::new();
            let mut pending = requested.into_iter();
            let mut active = 0usize;

            let mut downloaded = 0usize;
            let mut skipped = 0usize;
            let mut up_to_date = 0usize;
            let mut not_found = 0usize;
            loop {
                while active < max_jobs {
                    let Some((tile, allow_missing)) = pending.next() else {
                        break;
                    };
                    let client = client.clone();
                    let base_url = Arc::clone(&base_url);
                    let output = Arc::clone(&output);
                    join_set.spawn(async move {
                        let res = download_tile_with_options(
                            &client, &base_url, &output, &tile, options,
                        )
                        .await;
                        (allow_missing, res)
                    });
                    active += 1;
                }
                if active == 0 {
                    break;
                }
                match join_set.join_next().await {
                    Some(Ok((_, Ok(DownloadOutcome::Downloaded { path, bytes })))) => {
                        active -= 1;
                        downloaded += 1;
                        println!("DOWNLOADED: {} ({} bytes, CRC32 OK)", path.display(), bytes);
                    }
                    Some(Ok((_, Ok(DownloadOutcome::AlreadyExists(path))))) => {
                        active -= 1;
                        skipped += 1;
                        println!(
                            "EXISTS: {} (use --update or --force to re-download)",
                            path.display()
                        );
                    }
                    Some(Ok((_, Ok(DownloadOutcome::UpToDate(path))))) => {
                        active -= 1;
                        up_to_date += 1;
                        println!("UP TO DATE: {} (304 Not Modified)", path.display());
                    }
                    Some(Ok((true, Err(DownloadError::NotFound { tile, url })))) => {
                        active -= 1;
                        not_found += 1;
                        println!("MISSING: {tile} ({url}) — skipped");
                    }
                    Some(Ok((_, Err(e)))) => {
                        join_set.abort_all();
                        // Drain aborted workers so their temp-file cleanup guards run
                        // before the CLI returns an error.
                        while join_set.join_next().await.is_some() {}
                        return Err(e.into());
                    }
                    Some(Err(e)) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(format!("download worker failed: {e}").into());
                    }
                    None => break,
                }
            }
            if has_bbox
                && !ignore_missing
                && downloaded == 0
                && skipped == 0
                && up_to_date == 0
                && not_found > 0
            {
                return Err(format!(
                    "all {not_found} requested tile(s) returned HTTP 404/410; check --base-url or pass --ignore-missing"
                )
                .into());
            }
            let mut summary = vec![
                format!("{downloaded} downloaded"),
                format!("{skipped} already present"),
            ];
            if up_to_date > 0 {
                summary.push(format!("{up_to_date} up to date"));
            }
            if not_found > 0 {
                summary.push(format!("{not_found} not found (skipped)"));
            }
            println!("Done: {}.", summary.join(", "));
        }

        Commands::BuildSegments {
            pbf,
            lookups,
            filter_profile,
            report_profile,
            check_profile,
            elevation_dir,
            elevation_fallback_dir,
            output,
            skip_check,
        } => {
            let cfg = MapCreatorConfig {
                pbf_path: pbf,
                lookups_path: lookups,
                filter_profile_path: filter_profile,
                report_profile_path: report_profile,
                check_profile_path: check_profile,
                elevation_dir,
                elevation_fallback_dir,
                output_dir: output,
                skip_encoding_check: skip_check,
            };
            let stats = build_segments(&cfg)?;
            println!(
                "Built {} segment(s): nodes={}/{} ways={}/{} relations={} restrictions={}",
                stats.segments_written.len(),
                stats.nodes_kept,
                stats.nodes_parsed,
                stats.ways_kept,
                stats.ways_parsed,
                stats.relations_parsed,
                stats.restrictions_parsed,
            );
            for seg in &stats.segments_written {
                println!("  {}", seg.display());
            }
        }

        Commands::Diff {
            old_rd5,
            new_rd5,
            out_df5,
        } => {
            let delta = diff_rd5(read_segment_file(&old_rd5)?, read_segment_file(&new_rd5)?)?;
            fs::write(&out_df5, &delta)?;
            println!("Wrote {} bytes to {}", delta.len(), out_df5.display());
        }

        Commands::Patch {
            base_rd5,
            patch_df5,
            out_rd5,
        } => {
            let patched = apply_rd5_diff(
                read_segment_file(&base_rd5)?,
                read_segment_file(&patch_df5)?,
            )?;
            fs::write(&out_rd5, &patched)?;
            println!("Wrote {} bytes to {}", patched.len(), out_rd5.display());
        }

        Commands::Mcp { runtime } => {
            let RuntimeResources {
                profiles: store,
                segments: seg_source,
            } = init_runtime(&runtime)?;
            let mcp_route_cache_bytes = route_cache_bytes(&runtime);
            let server = BrouterMcpServer::new(
                seg_source,
                store as Arc<dyn ProfileRepository>,
                McpConfig {
                    max_concurrency: runtime.threads.max(1),
                    express_permits: runtime.express_permits,
                    timeout: Duration::from_secs(runtime.timeout_secs.max(1)),
                    route_cache_bytes: mcp_route_cache_bytes,
                    ui_base_url: runtime.ui_url,
                    openapi_yaml: Some(OPENAPI_YAML.to_owned()),
                    export_dir: runtime.export_dir,
                    offline: runtime.offline,
                    geocode_base_url: None,
                    allow_nominatim_fallback: runtime.allow_nominatim_fallback,
                },
            );
            info!(
                offline = runtime.offline,
                auto_download = runtime.auto_download,
                "BRouter MCP server starting on stdio"
            );
            serve_stdio(server)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e })?;
        }

        Commands::Healthcheck { url, timeout_secs } => {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(timeout_secs.max(1)))
                .build()?;
            let resp = client.get(&url).send().await?;
            if !resp.status().is_success() {
                return Err(format!("healthcheck {url} returned HTTP {}", resp.status()).into());
            }
        }
    }
    Ok(())
}

/// Formats a loopback-safe HTTP base URL for a bound `SocketAddr`, wrapping IPv6 addresses in brackets.
pub fn format_ui_base_url(bind: SocketAddr) -> String {
    let host = match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    format!("http://{host}:{}", bind.port())
}

// Hyper starts `header_read_timeout` as soon as a keep-alive connection goes idle;
// stay above nginx's 60 s default idle timeout to avoid racing proxies on non-idempotent POSTs.
const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(65);
// Stay below Docker/Cloud Run's default 10 s SIGKILL grace period so draining finishes
// or logs its timeout warning before the container is force-killed.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);

fn is_transient_accept_error(err: &std::io::Error) -> bool {
    !matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// Serves HTTP/1.1 connections with an explicit header read timeout (Slowloris defense)
/// and bounded graceful connection draining on shutdown.
async fn serve_http<F>(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    header_read_timeout: Duration,
    drain_timeout: Duration,
    shutdown: F,
) -> std::io::Result<()>
where
    F: std::future::Future<Output = ()>,
{
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_read_timeout);

    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            res = listener.accept() => match res {
                Ok((stream, _)) => stream,
                Err(err) => {
                    if is_transient_accept_error(&err) {
                        tracing::error!(error = %err, "TCP accept error; backing off briefly");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            () = &mut shutdown => {
                break;
            }
        };

        let _ = stream.set_nodelay(true);
        let io = hyper_util::rt::TokioIo::new(stream);
        let svc = hyper_util::service::TowerToHyperService::new(app.clone());
        let conn = http.serve_connection(io, svc);
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let _ = watcher.watch(conn).await;
        });
    }

    drop(listener);
    if tokio::time::timeout(drain_timeout, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = drain_timeout.as_secs(),
            "graceful shutdown drain timed out; terminating remaining connections"
        );
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_ui_base_url_handles_ipv4_and_ipv6_brackets() {
        assert_eq!(
            format_ui_base_url("127.0.0.1:17777".parse().unwrap()),
            "http://127.0.0.1:17777"
        );
        assert_eq!(
            format_ui_base_url("0.0.0.0:17777".parse().unwrap()),
            "http://127.0.0.1:17777"
        );
        assert_eq!(
            format_ui_base_url("[::1]:17777".parse().unwrap()),
            "http://[::1]:17777"
        );
        assert_eq!(
            format_ui_base_url("[::]:17777".parse().unwrap()),
            "http://[::1]:17777"
        );
        assert_eq!(
            format_ui_base_url("[2001:db8::1]:8080".parse().unwrap()),
            "http://[2001:db8::1]:8080"
        );
    }

    #[tokio::test]
    async fn cli_download_runs_concurrently_and_check_diff_patch_stream() {
        use axum::Router;
        use axum::routing::get;
        use brouter_mapaccess::rd5_diff::write_rd5_container;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Instant, SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_cli_test_{nonce}"));
        let out_dir = tmp.join("downloaded");
        fs::create_dir_all(&tmp).unwrap();

        let empty_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let rd5_bytes = Arc::new(write_rd5_container(10, 1_700_000_000, 3, &empty_tiles));

        // Mock mirror with 120ms delay per tile; 4 tiles sequentially would take >=480ms,
        // concurrently with jobs=4 should finish well under 400ms.
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let bytes_srv = Arc::clone(&rd5_bytes);
        let active_srv = Arc::clone(&active);
        let max_srv = Arc::clone(&max_active);
        let mirror = Router::new().route(
            "/{tile}",
            get(move || {
                let bytes = Arc::clone(&bytes_srv);
                let act = Arc::clone(&active_srv);
                let mx = Arc::clone(&max_srv);
                async move {
                    let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                    mx.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    act.fetch_sub(1, Ordering::SeqCst);
                    (*bytes).clone()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mirror).await;
        });

        run_cli(Cli {
            command: Commands::Download {
                output: out_dir.clone(),
                base_url: format!("http://{addr}"),
                bbox: None,
                force: false,
                update: false,
                ignore_missing: false,
                jobs: 4,
                tiles: vec![
                    "E0_N50".into(),
                    "E5_N50".into(),
                    "E10_N50".into(),
                    "E15_N50".into(),
                ],
            },
        })
        .await
        .expect("concurrent download must succeed");
        let observed_max = max_active.load(Ordering::SeqCst);
        assert!(
            (2..=4).contains(&observed_max),
            "expected bounded concurrent downloads (jobs=4), observed max_active={observed_max}"
        );

        // Streaming check, diff, and patch using FileSegmentReader
        run_cli(Cli {
            command: Commands::Check {
                path: out_dir.clone(),
                deep: false,
            },
        })
        .await
        .expect("streaming check must succeed");

        let df5_path = tmp.join("delta.df5");
        let patched_path = tmp.join("patched.rd5");
        run_cli(Cli {
            command: Commands::Diff {
                old_rd5: out_dir.join("E0_N50.rd5"),
                new_rd5: out_dir.join("E5_N50.rd5"),
                out_df5: df5_path.clone(),
            },
        })
        .await
        .expect("streaming diff must succeed");

        run_cli(Cli {
            command: Commands::Patch {
                base_rd5: out_dir.join("E0_N50.rd5"),
                patch_df5: df5_path,
                out_rd5: patched_path.clone(),
            },
        })
        .await
        .expect("streaming patch must succeed");
        assert!(patched_path.is_file());

        // Failing tile must abort sibling workers mid-download and remove their temp files.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fail_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fail_addr = fail_listener.local_addr().unwrap();
        let partial_bytes = Arc::clone(&rd5_bytes);
        let fail_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = fail_listener.accept().await {
                let bytes = Arc::clone(&partial_bytes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("E20_N50.rd5") {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else if req.contains("E25_N50.rd5") {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(&bytes[..bytes.len().min(64)]).await;
                        let _ = sock.flush().await;
                        // Keep the response open so the sibling worker holds an active
                        // temp file until the failing tile aborts the JoinSet.
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        let fail_dir = tmp.join("failed_download");
        let fail_t0 = Instant::now();
        let fail_res = run_cli(Cli {
            command: Commands::Download {
                output: fail_dir.clone(),
                base_url: format!("http://{fail_addr}"),
                bbox: None,
                force: false,
                update: false,
                ignore_missing: false,
                jobs: 2,
                tiles: vec!["E20_N50".into(), "E25_N50".into()],
            },
        })
        .await;
        assert!(
            fail_res.is_err(),
            "HTTP 403 tile must fail the download command"
        );
        assert!(
            fail_t0.elapsed() < Duration::from_secs(2),
            "failing download must abort slow siblings promptly, took {:?}",
            fail_t0.elapsed()
        );
        if fail_dir.is_dir() {
            for entry in fs::read_dir(&fail_dir).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_string_lossy();
                assert!(
                    !name.ends_with(".tmp"),
                    "aborted download left a temp file behind: {name}"
                );
            }
        }
        fail_srv.abort();
        srv.abort();

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn healthcheck_subcommand_checks_http_status() {
        use axum::{Router, http::StatusCode, response::Redirect, routing::get};

        let app = Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .route("/redir", get(|| async { Redirect::temporary("/ok") }))
            .route("/fail", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let ok = run_cli(Cli {
            command: Commands::Healthcheck {
                url: format!("http://{addr}/ok"),
                timeout_secs: 2,
            },
        })
        .await;
        assert!(ok.is_ok(), "expected 200 OK healthcheck to succeed: {ok:?}");

        let redir = run_cli(Cli {
            command: Commands::Healthcheck {
                url: format!("http://{addr}/redir"),
                timeout_secs: 2,
            },
        })
        .await;
        assert!(
            redir.is_err(),
            "expected redirect healthcheck to fail without following"
        );

        let fail = run_cli(Cli {
            command: Commands::Healthcheck {
                url: format!("http://{addr}/fail"),
                timeout_secs: 2,
            },
        })
        .await;
        assert!(fail.is_err(), "expected 503 healthcheck to fail");

        server.abort();
    }

    #[tokio::test]
    async fn cli_download_bbox_skips_404_and_explicit_404_respects_ignore_missing() {
        use axum::{Router, extract::Path as AxumPath, http::StatusCode, response::IntoResponse, routing::get};
        use brouter_mapaccess::rd5_diff::write_rd5_container;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_cli_bbox_404_{nonce}"));
        let out_dir = tmp.join("segments");
        fs::create_dir_all(&tmp).unwrap();

        let empty_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let rd5_bytes = Arc::new(write_rd5_container(10, 1_700_000_000, 3, &empty_tiles));

        let mirror = Router::new().route(
            "/{tile}",
            get(move |AxumPath(tile): AxumPath<String>| {
                let bytes = Arc::clone(&rd5_bytes);
                async move {
                    if tile == "E0_N50.rd5" {
                        (StatusCode::OK, (*bytes).clone()).into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mirror).await;
        });

        // --bbox covers E0_N50 (200) and E5_N50 (404 ocean tile): must succeed and write E0_N50.rd5.
        run_cli(Cli {
            command: Commands::Download {
                output: out_dir.clone(),
                base_url: format!("http://{addr}"),
                bbox: Some("0,50,10,55".into()),
                force: false,
                update: false,
                ignore_missing: false,
                jobs: 2,
                tiles: Vec::new(),
            },
        })
        .await
        .expect("--bbox must skip 404 ocean tiles");
        assert!(out_dir.join("E0_N50.rd5").is_file());
        assert!(!out_dir.join("E5_N50.rd5").exists());

        // Explicit missing tile without --ignore-missing must fail.
        let explicit_fail = run_cli(Cli {
            command: Commands::Download {
                output: out_dir.clone(),
                base_url: format!("http://{addr}"),
                bbox: None,
                force: false,
                update: false,
                ignore_missing: false,
                jobs: 1,
                tiles: vec!["E5_N50".into()],
            },
        })
        .await;
        assert!(explicit_fail.is_err(), "explicit 404 must fail without --ignore-missing");

        // --bbox where every single tile returns 404 must fail unless --ignore-missing is set.
        let all_missing_bbox = run_cli(Cli {
            command: Commands::Download {
                output: out_dir.clone(),
                base_url: format!("http://{addr}"),
                bbox: Some("5,50,10,55".into()),
                force: false,
                update: false,
                ignore_missing: false,
                jobs: 1,
                tiles: Vec::new(),
            },
        })
        .await;
        assert!(
            all_missing_bbox.is_err(),
            "all-404 --bbox must fail without --ignore-missing"
        );

        // Explicit missing tile with --ignore-missing must succeed.
        run_cli(Cli {
            command: Commands::Download {
                output: out_dir.clone(),
                base_url: format!("http://{addr}"),
                bbox: None,
                force: false,
                update: false,
                ignore_missing: true,
                jobs: 1,
                tiles: vec!["E5_N50".into()],
            },
        })
        .await
        .expect("explicit 404 must succeed with --ignore-missing");

        srv.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn serve_http_enforces_header_read_timeout() {
        use axum::{Router, routing::get};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = Router::new().route("/ok", get(|| async { "ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let srv_shutdown = shutdown.clone();
        let srv = tokio::spawn(async move {
            serve_http(
                listener,
                app,
                Duration::from_millis(150),
                Duration::from_secs(2),
                async move { srv_shutdown.cancelled().await },
            )
            .await
        });

        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(b"GET /ok HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        sock.flush().await.unwrap();

        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf))
            .await
            .expect("server must close slow-header connection promptly")
            .unwrap();
        assert_eq!(n, 0, "expected EOF after header read timeout");

        shutdown.cancel();
        srv.await.unwrap().unwrap();
    }
}

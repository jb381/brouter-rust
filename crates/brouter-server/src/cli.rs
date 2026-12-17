//! Unified `brouter` CLI subcommands (`serve`, `route`, `check`, `download`, `build-segments`, `diff`, `patch`, `mcp`).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, TurnInstructionMode};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_mapaccess::rd5_diff::{apply_rd5_diff, diff_rd5};
use brouter_mapaccess::{FileSegmentSource, PhysicalFile, SegmentReader, SegmentSource};
use brouter_mcp::{BrouterMcpServer, McpConfig, ProfileRepository, serve_stdio};
use clap::{Parser, Subcommand};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::download::{
    DEFAULT_SEGMENTS_BASE_URL, DownloadOnDemandSegmentSource, DownloadOutcome,
    build_download_client, download_tile, parse_bbox_tiles, validate_tile_name,
};
use crate::http::{AppState, McpHttpConfig, OPENAPI_YAML, build_router};
use crate::params::parse_lonlats;
use crate::profiles::ProfileStore;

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

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the HTTP routing server (compatible with brouter-web & optional built-in Leptos UI)
    Serve {
        /// Directory containing 5°×5° `.rd5` segment files
        #[arg(long)]
        segments: PathBuf,
        /// Directory containing `.brf` profiles and `lookups.dat`
        #[arg(long)]
        profiles: PathBuf,
        /// Explicit path to `lookups.dat` (defaults to `<profiles>/lookups.dat`)
        #[arg(long)]
        lookups: Option<PathBuf>,
        /// Optional directory for uploaded custom profiles
        #[arg(long)]
        custom_profiles: Option<PathBuf>,
        /// Optional directory for shared profiles
        #[arg(long)]
        shared_profiles: Option<PathBuf>,
        /// Optional built Leptos UI `dist/` directory to serve at `/`
        #[arg(long)]
        ui_dir: Option<PathBuf>,
        /// Address to bind HTTP listener on
        #[arg(long, default_value = "127.0.0.1:17777")]
        bind: SocketAddr,
        /// Max concurrent routing requests
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Max routing time per request in seconds
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
        /// Cross-request verified 1/32° micro-tile LRU cache budget in MiB (0 disables)
        #[arg(long, default_value_t = 64)]
        tile_cache_mb: usize,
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
        /// Opt-in rate-limited public Nominatim fallback for MCP `geocode` when Photon fails
        #[arg(long, default_value_t = false)]
        allow_nominatim_fallback: bool,
        /// Optional base URL of the Web UI for clickable MCP route permalinks
        #[arg(long)]
        ui_url: Option<String>,
        /// Optional directory where MCP `export_route_gpx` is allowed to write `.gpx` files
        #[arg(long)]
        export_dir: Option<PathBuf>,
        /// Disable outbound network calls (such as MCP `geocode`)
        #[arg(long, default_value_t = false)]
        offline: bool,
        /// Automatically download missing 5°×5° `.rd5` tiles on demand with CRC32 verification
        #[arg(long, default_value_t = false)]
        auto_download: bool,
        /// Base URL for `--auto-download` `.rd5` segment mirror
        #[arg(long, default_value = DEFAULT_SEGMENTS_BASE_URL)]
        segments_base_url: String,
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
        /// Turn instruction mode (`0..=7`)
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
    Check {
        /// Path to a single `.rd5` file or directory of `.rd5` files
        path: PathBuf,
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
        #[arg(long, default_value_t = false)]
        force: bool,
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
        /// Directory containing 5°×5° `.rd5` segment files
        #[arg(long)]
        segments: PathBuf,
        /// Directory containing `.brf` profiles and `lookups.dat`
        #[arg(long)]
        profiles: PathBuf,
        /// Explicit path to `lookups.dat` (defaults to `<profiles>/lookups.dat`)
        #[arg(long)]
        lookups: Option<PathBuf>,
        /// Optional directory for saving validated custom profiles
        #[arg(long)]
        custom_profiles: Option<PathBuf>,
        /// Optional directory for shared profiles
        #[arg(long)]
        shared_profiles: Option<PathBuf>,
        /// Optional base URL of a running BRouter Web UI (e.g. `http://127.0.0.1:17777`) for clickable route permalinks
        #[arg(long)]
        ui_url: Option<String>,
        /// Max concurrent routing tasks
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Max routing time per tool call in seconds
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
        /// Cross-request verified 1/32° micro-tile LRU cache budget in MiB (0 disables)
        #[arg(long, default_value_t = 64)]
        tile_cache_mb: usize,
        /// Optional directory where `export_route_gpx` is allowed to write `.gpx` files
        #[arg(long)]
        export_dir: Option<PathBuf>,
        /// Disable outbound network tools such as `geocode`
        #[arg(long, default_value_t = false)]
        offline: bool,
        /// Opt-in rate-limited public Nominatim fallback for `geocode` when Photon fails
        #[arg(long, default_value_t = false)]
        allow_nominatim_fallback: bool,
        /// Automatically download missing 5°×5° `.rd5` tiles on demand with CRC32 verification
        #[arg(long, default_value_t = false)]
        auto_download: bool,
        /// Base URL for `--auto-download` `.rd5` segment mirror
        #[arg(long, default_value = DEFAULT_SEGMENTS_BASE_URL)]
        segments_base_url: String,
    },
}

#[derive(Debug)]
struct BytesReader {
    name: String,
    data: Vec<u8>,
}

impl BytesReader {
    fn from_file(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            name: path.display().to_string(),
            data: fs::read(path)?,
        })
    }
}

impl SegmentReader for BytesReader {
    fn name(&self) -> &str {
        &self.name
    }

    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> brouter_mapaccess::Result<()> {
        let start = offset as usize;
        let end = start.checked_add(buf.len()).ok_or_else(|| {
            brouter_mapaccess::MapAccessError::CorruptFile {
                file: self.name.clone(),
                detail: "offset overflow".into(),
            }
        })?;
        if end > self.data.len() {
            return Err(brouter_mapaccess::MapAccessError::CorruptFile {
                file: self.name.clone(),
                detail: "unexpected EOF".into(),
            });
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }
}

pub async fn run_cli(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Serve {
            segments,
            profiles,
            lookups,
            custom_profiles,
            shared_profiles,
            ui_dir,
            bind,
            threads,
            timeout_secs,
            tile_cache_mb,
            rfc_mime_type,
            no_mcp,
            mcp_stateless,
            mcp_allowed_hosts,
            mcp_allowed_origins,
            mcp_bearer_token,
            allow_nominatim_fallback,
            ui_url,
            export_dir,
            offline,
            auto_download,
            segments_base_url,
        } => {
            if offline && auto_download {
                return Err("--offline cannot be combined with --auto-download".into());
            }
            let lookups_path = lookups.unwrap_or_else(|| profiles.join("lookups.dat"));
            let store = Arc::new(ProfileStore::new(
                &lookups_path,
                &profiles,
                custom_profiles,
                shared_profiles,
            )?);
            let file_source = Arc::new(
                FileSegmentSource::new(&segments)
                    .with_tile_cache_bytes(tile_cache_mb.saturating_mul(1024 * 1024)),
            );
            let seg_source: Arc<dyn SegmentSource> = if auto_download {
                Arc::new(DownloadOnDemandSegmentSource::new(
                    file_source,
                    segments_base_url,
                    tokio::runtime::Handle::current(),
                )?)
            } else {
                file_source
            };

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

                let effective_ui_url = ui_url.or_else(|| {
                    ui_dir.as_ref().map(|_| {
                        let host = if bind.ip().is_unspecified() {
                            "127.0.0.1".to_owned()
                        } else {
                            bind.ip().to_string()
                        };
                        format!("http://{host}:{}", bind.port())
                    })
                });
                Some(McpHttpConfig {
                    allowed_hosts,
                    allowed_origins,
                    bearer_token,
                    ui_base_url: effective_ui_url,
                    export_dir,
                    offline,
                    geocode_base_url: None,
                    allow_nominatim_fallback,
                    stateless: mcp_stateless,
                    cancellation_token: mcp_ct.clone(),
                })
            };

            let state = AppState {
                segments: seg_source,
                profiles: store,
                concurrency: Arc::new(Semaphore::new(threads.max(1))),
                max_running_time: Duration::from_secs(timeout_secs.max(1)),
                use_rfc_mime_type: rfc_mime_type,
                ui_dist_dir: ui_dir,
                mcp,
            };
            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(bind).await?;
            info!(%bind, mcp = !no_mcp, mcp_stateless, auto_download, "BRouter HTTP server listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    mcp_ct.cancel();
                })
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
            let engine = RoutingEngine::new(source, compiled);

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

        Commands::Check { path } => {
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
                let pf = PhysicalFile::open(Arc::new(BytesReader::from_file(&f)?), None)?;
                pf.check_integrity()?;
                println!("OK: {}", f.display());
            }
        }

        Commands::Download {
            output,
            base_url,
            bbox,
            force,
            tiles,
        } => {
            let mut requested = BTreeSet::new();
            if let Some(b) = bbox {
                for tile in parse_bbox_tiles(&b)? {
                    requested.insert(tile);
                }
            }
            for raw in tiles {
                requested.insert(validate_tile_name(&raw)?);
            }
            if requested.is_empty() {
                return Err(
                    "specify at least one tile name (e.g. E10_N50) or --bbox min_lon,min_lat,max_lon,max_lat"
                        .into(),
                );
            }
            let client = build_download_client()?;
            let mut downloaded = 0usize;
            let mut skipped = 0usize;
            for tile in requested {
                match download_tile(&client, &base_url, &output, &tile, force).await? {
                    DownloadOutcome::Downloaded { path, bytes } => {
                        downloaded += 1;
                        println!("DOWNLOADED: {} ({} bytes, CRC32 OK)", path.display(), bytes);
                    }
                    DownloadOutcome::AlreadyExists(path) => {
                        skipped += 1;
                        println!("EXISTS: {} (use --force to re-download)", path.display());
                    }
                }
            }
            println!("Done: {downloaded} downloaded, {skipped} already present.");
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
            let old_bytes = Arc::new(BytesReader::from_file(&old_rd5)?);
            let new_bytes = Arc::new(BytesReader::from_file(&new_rd5)?);
            let delta = diff_rd5(old_bytes, new_bytes)?;
            fs::write(&out_df5, &delta)?;
            println!("Wrote {} bytes to {}", delta.len(), out_df5.display());
        }

        Commands::Patch {
            base_rd5,
            patch_df5,
            out_rd5,
        } => {
            let base_bytes = Arc::new(BytesReader::from_file(&base_rd5)?);
            let patch_bytes = Arc::new(BytesReader::from_file(&patch_df5)?);
            let patched = apply_rd5_diff(base_bytes, patch_bytes)?;
            fs::write(&out_rd5, &patched)?;
            println!("Wrote {} bytes to {}", patched.len(), out_rd5.display());
        }

        Commands::Mcp {
            segments,
            profiles,
            lookups,
            custom_profiles,
            shared_profiles,
            ui_url,
            threads,
            timeout_secs,
            tile_cache_mb,
            export_dir,
            offline,
            allow_nominatim_fallback,
            auto_download,
            segments_base_url,
        } => {
            if offline && auto_download {
                return Err("--offline cannot be combined with --auto-download".into());
            }
            let lookups_path = lookups.unwrap_or_else(|| profiles.join("lookups.dat"));
            let store = Arc::new(ProfileStore::new(
                &lookups_path,
                &profiles,
                custom_profiles,
                shared_profiles,
            )?) as Arc<dyn ProfileRepository>;
            let file_source = Arc::new(
                FileSegmentSource::new(&segments)
                    .with_tile_cache_bytes(tile_cache_mb.saturating_mul(1024 * 1024)),
            );
            let seg_source: Arc<dyn SegmentSource> = if auto_download {
                Arc::new(DownloadOnDemandSegmentSource::new(
                    file_source,
                    segments_base_url,
                    tokio::runtime::Handle::current(),
                )?)
            } else {
                file_source
            };
            let server = BrouterMcpServer::new(
                seg_source,
                store,
                McpConfig {
                    max_concurrency: threads.max(1),
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    ui_base_url: ui_url,
                    openapi_yaml: Some(OPENAPI_YAML.to_owned()),
                    export_dir,
                    offline,
                    geocode_base_url: None,
                    allow_nominatim_fallback,
                },
            );
            info!(offline, auto_download, "BRouter MCP server starting on stdio");
            serve_stdio(server)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e })?;
        }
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

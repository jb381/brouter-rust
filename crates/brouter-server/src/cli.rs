//! Unified `brouter` CLI subcommands (`serve`, `route`, `check`, `build-segments`, `diff`, `patch`, `mcp`).

use std::collections::HashMap;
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
use tracing::info;

use crate::http::{AppState, OPENAPI_YAML, build_router};
use crate::params::parse_lonlats;
use crate::profiles::ProfileStore;

#[derive(Debug, Parser)]
#[command(name = "brouter", version, about = "BRouter Rust routing engine, HTTP server, and segment compiler")]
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
        /// Use RFC 7946 `application/geo+json` instead of legacy `application/vnd.geo+json`
        #[arg(long, default_value_t = false)]
        rfc_mime_type: bool,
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
            rfc_mime_type,
        } => {
            let lookups_path = lookups.unwrap_or_else(|| profiles.join("lookups.dat"));
            let store = Arc::new(ProfileStore::new(
                &lookups_path,
                &profiles,
                custom_profiles,
                shared_profiles,
            )?);
            let seg_source = Arc::new(FileSegmentSource::new(&segments));
            let state = AppState {
                segments: seg_source,
                profiles: store,
                concurrency: Arc::new(Semaphore::new(threads.max(1))),
                max_running_time: Duration::from_secs(timeout_secs.max(1)),
                use_rfc_mime_type: rfc_mime_type,
                ui_dist_dir: ui_dir,
            };
            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(bind).await?;
            info!(%bind, "BRouter HTTP server listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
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
        } => {
            let lookups_path = lookups.unwrap_or_else(|| profiles.join("lookups.dat"));
            let store = Arc::new(ProfileStore::new(
                &lookups_path,
                &profiles,
                custom_profiles,
                shared_profiles,
            )?) as Arc<dyn ProfileRepository>;
            let seg_source = Arc::new(FileSegmentSource::new(&segments)) as Arc<dyn SegmentSource>;
            let server = BrouterMcpServer::new(
                seg_source,
                store,
                McpConfig {
                    max_concurrency: threads.max(1),
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    ui_base_url: ui_url,
                    openapi_yaml: Some(OPENAPI_YAML.to_owned()),
                },
            );
            info!("BRouter MCP server starting on stdio");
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

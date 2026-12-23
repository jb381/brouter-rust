//! Nested `brouter pois <subcommand>` CLI (`fetch`, `build`, `sync`, `download`, `check`, `status`).

use std::fs;
use std::path::PathBuf;

use brouter_map_creator::{
    PoiExtractConfig, ReleasePublishConfig, build_poi_release, extract_pois_from_pbf,
};
use brouter_pois::{CoveragePolygon, MapBounds, parse_poly_str};
use clap::Subcommand;

use crate::download::build_download_client;
use crate::pois::regions::{
    DEFAULT_GEOFABRIK_BASE_URL, GeofabrikExtract, resolve_region_preset,
};
use crate::pois::store::{FilePoiStore, check_poi_dataset};
use crate::pois::sync::{
    PoiSyncConfig, download_poi_release, fetch_geofabrik_extract, run_poi_sync,
};

#[derive(Debug, Subcommand)]
pub enum PoisSubcommand {
    /// Download raw Geofabrik `.osm.pbf` + `.poly` extracts for local or batch POI builds
    Fetch {
        /// Region preset (`pilot`, `dach`, `central-europe`, `europe`) or Geofabrik path (`europe/luxembourg`)
        #[arg(long)]
        region: Option<String>,
        /// Additional explicit Geofabrik extract paths (repeatable, e.g. `europe/germany/hessen`)
        #[arg(long = "extract")]
        extracts: Vec<String>,
        /// Target directory for downloaded `.osm.pbf` and `.poly` files
        #[arg(short, long)]
        output: PathBuf,
        /// Geofabrik download base URL
        #[arg(long, default_value = DEFAULT_GEOFABRIK_BASE_URL)]
        base_url: String,
        /// Skip re-downloading extracts newer than N days (`0` = never refresh existing)
        #[arg(long, default_value_t = 0)]
        max_age_days: u64,
        /// Force re-download even if files already exist
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Safety cap per downloaded `.osm.pbf` file in MiB (default 6144 MiB)
        #[arg(long, default_value_t = 6144)]
        max_pbf_mb: u64,
    },

    /// Build an immutable `.bpoi` v1 release from local `.osm.pbf` file(s) and coverage polygon(s)
    Build {
        /// Input OSM `.pbf` file(s) (repeatable for multi-region border-deduplicated builds)
        #[arg(long = "pbf", required = true)]
        pbfs: Vec<PathBuf>,
        /// Optional Osmosis/Geofabrik `.poly` coverage file(s) corresponding to `--pbf` inputs
        #[arg(long = "coverage")]
        coverages: Vec<PathBuf>,
        /// Optional explicit complete rectangular coverage `min_lon,min_lat,max_lon,max_lat`
        #[arg(long, allow_hyphen_values = true)]
        coverage_bbox: Option<String>,
        /// Output root directory (writes `<output>/v1/releases/<release>/` + `current.json`)
        #[arg(short, long)]
        output: PathBuf,
        /// Scratch directory for Pass-1 multipolygon way spool
        #[arg(long)]
        work_dir: Option<PathBuf>,
        /// Explicit immutable release ID (defaults to `r<unix_timestamp>`)
        #[arg(long)]
        release_id: Option<String>,
        /// Skip multipolygon relations (nodes & ways only)
        #[arg(long, default_value_t = false)]
        no_relations: bool,
        /// Skip deep round-trip verification of each encoded tile
        #[arg(long, default_value_t = false)]
        skip_verify: bool,
    },

    /// End-to-end fetch -> extract -> deduplicate -> verify -> publish immutable `.bpoi` release
    Sync {
        /// Region preset (`pilot`, `dach`, `central-europe`, `europe`) or Geofabrik path
        #[arg(long)]
        region: Option<String>,
        /// Explicit Geofabrik extract path(s) (repeatable)
        #[arg(long = "extract")]
        extracts: Vec<String>,
        /// Geofabrik download base URL
        #[arg(long, default_value = DEFAULT_GEOFABRIK_BASE_URL)]
        base_url: String,
        /// Scratch working directory for PBF staging and way spools
        #[arg(long)]
        work_dir: PathBuf,
        /// Output root directory (writes `<output>/v1/...`)
        #[arg(short, long)]
        output: PathBuf,
        /// Explicit immutable release ID
        #[arg(long)]
        release_id: Option<String>,
        /// Refresh cached PBF extracts older than N days (`0` = reuse existing)
        #[arg(long, default_value_t = 7)]
        max_age_days: u64,
        /// Force re-download of all PBF extracts
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Safety cap per downloaded `.osm.pbf` file in MiB (set to e.g. 2048 on 8 GiB Cloud Run Jobs)
        #[arg(long, default_value_t = 6144)]
        max_pbf_mb: u64,
        /// Keep downloaded `.osm.pbf` files in `--work-dir` after extraction (deleted by default to save disk/RAM)
        #[arg(long, default_value_t = false)]
        keep_pbfs: bool,
        /// Skip multipolygon relations
        #[arg(long, default_value_t = false)]
        no_relations: bool,
    },

    /// Download and CRC32-verify pre-built `.bpoi` v1 tiles from a manifest mirror
    Download {
        /// Base URL of a `.bpoi` v1 release mirror (serving `current.json` and `releases/<id>/...`)
        #[arg(long)]
        base_url: String,
        /// Optional bounding box `min_lon,min_lat,max_lon,max_lat` to install a geographic subset
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// Target local POI dataset root directory
        #[arg(short, long)]
        output: PathBuf,
        /// Re-download tiles even if verified copies already exist
        #[arg(long, default_value_t = false)]
        force: bool,
    },

    /// Verify `v1/current.json`, `manifest.json`, and CRC32 integrity of installed `.bpoi` tiles
    Check {
        /// Path to POI dataset root directory
        path: PathBuf,
        /// Deep-verify every record's coordinates, cell placement, sort order, and UTF-8 strings
        #[arg(long, default_value_t = false)]
        deep: bool,
    },

    /// Print status, freshness, and coverage summary of a local `.bpoi` dataset
    Status {
        /// Path to POI dataset root directory
        path: PathBuf,
        /// Emit machine-readable JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

fn collect_extracts(
    region: Option<String>,
    explicit: Vec<String>,
) -> Result<Vec<GeofabrikExtract>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    if let Some(r) = region {
        out.extend(resolve_region_preset(&r)?);
    }
    for e in explicit {
        out.push(GeofabrikExtract::from_path(&e)?);
    }
    if out.is_empty() {
        return Err(
            "specify --region <pilot|dach|central-europe|europe> or at least one --extract <geofabrik-path>"
                .into(),
        );
    }
    // Deduplicate preserving order
    let mut seen = std::collections::HashSet::new();
    out.retain(|e| seen.insert(e.id.clone()));
    Ok(out)
}

fn parse_bbox_arg(raw: &str) -> Result<MapBounds, Box<dyn std::error::Error>> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err("expected bbox `min_lon,min_lat,max_lon,max_lat`".into());
    }
    let nums: Vec<f64> = parts
        .iter()
        .map(|s| s.parse::<f64>())
        .collect::<Result<_, _>>()?;
    let b = MapBounds {
        west: nums[0],
        south: nums[1],
        east: nums[2],
        north: nums[3],
    };
    if !b.is_valid() {
        return Err(format!("invalid bounding box `{raw}`").into());
    }
    Ok(b)
}

pub async fn run_pois_cli(cmd: PoisSubcommand) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        PoisSubcommand::Fetch {
            region,
            extracts,
            output,
            base_url,
            max_age_days,
            force,
            max_pbf_mb,
        } => {
            let list = collect_extracts(region, extracts)?;
            let client = build_download_client()?;
            let max_bytes = max_pbf_mb.saturating_mul(1024 * 1024);
            for ext in &list {
                let res = fetch_geofabrik_extract(
                    &client,
                    &base_url,
                    ext,
                    &output,
                    max_bytes,
                    force,
                    max_age_days,
                )
                .await?;
                let state = if res.reused_existing {
                    "REUSED"
                } else {
                    "FETCHED"
                };
                println!(
                    "{state}: {} ({} bytes) -> {}",
                    ext.path,
                    res.pbf_bytes,
                    res.pbf_path.display()
                );
            }
            println!("Done: {} extract(s) ready in {}", list.len(), output.display());
        }

        PoisSubcommand::Build {
            pbfs,
            coverages,
            coverage_bbox,
            output,
            work_dir,
            release_id,
            no_relations,
            skip_verify,
        } => {
            if !coverages.is_empty() && coverages.len() != pbfs.len() {
                return Err(format!(
                    "--coverage count ({}) must either be 0 or match --pbf count ({})",
                    coverages.len(),
                    pbfs.len()
                )
                .into());
            }
            let bbox_poly = match coverage_bbox {
                Some(raw) => Some(CoveragePolygon::from_bbox("bbox", parse_bbox_arg(&raw)?)?),
                None => None,
            };

            let mut shards = Vec::with_capacity(pbfs.len());
            for (idx, pbf_path) in pbfs.into_iter().enumerate() {
                let mut polys = Vec::new();
                if let Some(poly_path) = coverages.get(idx) {
                    let raw = fs::read_to_string(poly_path)?;
                    polys.push(parse_poly_str(&raw)?);
                } else if let Some(b) = &bbox_poly {
                    polys.push(b.clone());
                }

                let source_id = pbf_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("local")
                    .to_owned();
                let shard = extract_pois_from_pbf(&PoiExtractConfig {
                    pbf_path,
                    source_id,
                    source_url: None,
                    source_sha256: None,
                    source_md5: None,
                    coverage_polygons: polys,
                    work_dir: work_dir.clone(),
                    include_relations: !no_relations,
                    fallback_source_timestamp: None,
                })?;
                shards.push(shard);
            }

            let mut pub_cfg = ReleasePublishConfig::new(&output);
            pub_cfg.release_id = release_id;
            pub_cfg.verify_tiles = !skip_verify;
            let res = build_poi_release(&shards, &pub_cfg)?;
            println!(
                "Published release `{}`: records={} present_tiles={} empty_tiles={} bytes={} manifest={}",
                res.release_id,
                res.total_records,
                res.present_tiles,
                res.empty_tiles,
                res.total_tile_bytes,
                res.manifest_path.display()
            );
        }

        PoisSubcommand::Sync {
            region,
            extracts,
            base_url,
            work_dir,
            output,
            release_id,
            max_age_days,
            force,
            max_pbf_mb,
            keep_pbfs,
            no_relations,
        } => {
            let list = collect_extracts(region, extracts)?;
            let res = run_poi_sync(&PoiSyncConfig {
                extracts: list,
                geofabrik_base_url: base_url,
                work_dir,
                output_dir: output,
                release_id,
                max_age_days,
                force,
                max_pbf_bytes: max_pbf_mb.saturating_mul(1024 * 1024),
                keep_pbfs,
                include_relations: !no_relations,
                verify_tiles: true,
            })
            .await?;
            println!(
                "Synced release `{}`: records={} present_tiles={} empty_tiles={} bytes={}",
                res.release_id,
                res.total_records,
                res.present_tiles,
                res.empty_tiles,
                res.total_tile_bytes,
            );
        }

        PoisSubcommand::Download {
            base_url,
            bbox,
            output,
            force,
        } => {
            let parsed_bbox = match bbox {
                Some(raw) => Some(parse_bbox_arg(&raw)?),
                None => None,
            };
            let summary = download_poi_release(&base_url, &output, parsed_bbox, force).await?;
            println!(
                "Installed release `{}`: downloaded={} reused={} empty={} bytes={}",
                summary.release,
                summary.tiles_downloaded,
                summary.tiles_reused,
                summary.empty_tiles_recorded,
                summary.total_bytes,
            );
        }

        PoisSubcommand::Check { path, deep } => {
            let summary = check_poi_dataset(&path, deep)?;
            println!(
                "OK: release={} present_tiles={} empty_tiles={} records={} mode={}",
                summary.release,
                summary.present_checked,
                summary.empty_entries,
                summary.total_records,
                if summary.deep { "deep" } else { "container" },
            );
        }

        PoisSubcommand::Status { path, json } => {
            let store = FilePoiStore::open(path, 0);
            let status = store.status();
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else if status.available {
                println!(
                    "Release: {} (schema v{} / {})",
                    status.release.as_deref().unwrap_or("-"),
                    status.schema,
                    status.schema_fingerprint
                );
                println!(
                    "Tiles:   {} total ({} present, {} verified empty)",
                    status.tile_count, status.present_tile_count, status.empty_tile_count
                );
                println!("Records: {}", status.total_records);
                if let Some(ts) = status.source_timestamp {
                    println!("OSM ts:  {ts}");
                }
            } else {
                println!("No active POI release found.");
            }
        }
    }
    Ok(())
}

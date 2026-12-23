//! Multi-source POI shard merger and immutable release publisher.
//!
//! Writes immutable releases under:
//! ```text
//! <output_dir>/v1/releases/<release>/manifest.json
//! <output_dir>/v1/releases/<release>/tiles/E8_N50.bpoi
//! <output_dir>/v1/current.json
//! ```
//! Deduplicates globally by typed `OsmId`, rasterizes the union of source coverage polygons
//! conservatively, verifies every encoded tile, and publishes `current.json` atomically.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static PUBLISH_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

use brouter_pois::{
    BPOI_FORMAT_VERSION, BpoiTileInput, CLASSIFICATION_SCHEMA_VERSION, CoverageMask,
    CurrentReleasePointer, OsmId, PoiCategory, PoiManifest, PoiManifestTile, PoiRecord, TileCoord,
    TileState, decode_bpoi_tile, encode_bpoi_tile, rasterize_polygons_to_masks,
    schema_fingerprint_hex,
};
use tracing::info;

use crate::error::{MapCreatorError, Result};
use crate::pois::extract::ExtractedPoiShard;

/// Configuration for publishing an immutable `.bpoi` release from 1..N extracted shards.
#[derive(Debug, Clone)]
pub struct ReleasePublishConfig {
    /// Root POI dataset directory (releases are written under `<output_dir>/v1/`).
    pub output_dir: PathBuf,
    /// Immutable release identifier (e.g. `"20261223-180000"`). If `None`, generated from UTC timestamp.
    pub release_id: Option<String>,
    /// Optional explicit build timestamp (Unix seconds). Defaults to current wall clock.
    pub built_at: Option<u64>,
    /// Compress tile payloads with zlib level 6 (default: `true`).
    pub compress: bool,
    /// Deep-verify every encoded `.bpoi` tile before publishing `current.json` (default: `true`).
    pub verify_tiles: bool,
    /// Update `v1/current.json` atomically after all tiles & manifest succeed (default: `true`).
    pub update_current_pointer: bool,
}

impl ReleasePublishConfig {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            release_id: None,
            built_at: None,
            compress: true,
            verify_tiles: true,
            update_current_pointer: true,
        }
    }
}

/// Summary returned after publishing an immutable POI release.
#[derive(Debug, Clone)]
pub struct PoiReleaseResult {
    pub release_id: String,
    pub release_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub current_pointer_path: Option<PathBuf>,
    pub manifest: PoiManifest,
    pub total_records: u64,
    pub present_tiles: usize,
    pub empty_tiles: usize,
    pub total_tile_bytes: u64,
}

/// Merges `shards`, deduplicates globally by `OsmId` (preferring newest `source_timestamp`, then
/// deterministic `source_id` tie-breaking), rasterizes the union of coverage polygons
/// conservatively, encodes & verifies all `.bpoi` tiles, and publishes an immutable release.
pub fn build_poi_release(
    shards: &[ExtractedPoiShard],
    cfg: &ReleasePublishConfig,
) -> Result<PoiReleaseResult> {
    if shards.is_empty() {
        return Err(MapCreatorError::InvalidData(
            "cannot publish POI release from zero source shards".into(),
        ));
    }
    let now_dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let built_at = cfg.built_at.unwrap_or(now_dur.as_secs());
    let release_id = cfg.release_id.clone().unwrap_or_else(|| {
        let seq = PUBLISH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            "r{built_at}-{:09x}-{}-{seq}",
            now_dur.subsec_nanos(),
            std::process::id()
        )
    });
    if release_id.trim().is_empty()
        || release_id.contains('/')
        || release_id.contains('\\')
        || release_id.contains("..")
    {
        return Err(MapCreatorError::InvalidData(format!(
            "invalid release id `{release_id}`"
        )));
    }

    // 1. Global deduplication across all source extracts by typed OsmId.
    //    Prefer highest source_timestamp, then lexicographically latest source_id for determinism.
    struct RankedRecord<'a> {
        source_ts: u64,
        source_id: &'a str,
        record: &'a PoiRecord,
    }
    let mut dedup: HashMap<OsmId, RankedRecord<'_>> = HashMap::new();
    let mut all_polygons = Vec::new();
    let mut sources_meta = Vec::with_capacity(shards.len());
    let mut min_source_ts: Option<u64> = None;

    for shard in shards {
        sources_meta.push(shard.source.clone());
        all_polygons.extend(shard.coverage_polygons.iter().cloned());
        let ts = shard.source.source_timestamp.unwrap_or(0);
        if let Some(real_ts) = shard.source.source_timestamp {
            min_source_ts = Some(min_source_ts.map_or(real_ts, |cur| cur.min(real_ts)));
        }
        for rec in &shard.records {
            match dedup.get_mut(&rec.osm_id) {
                Some(existing) => {
                    let take_new = (ts, shard.source.id.as_str())
                        > (existing.source_ts, existing.source_id);
                    if take_new {
                        existing.source_ts = ts;
                        existing.source_id = shard.source.id.as_str();
                        existing.record = rec;
                    }
                }
                None => {
                    dedup.insert(
                        rec.osm_id,
                        RankedRecord {
                            source_ts: ts,
                            source_id: shard.source.id.as_str(),
                            record: rec,
                        },
                    );
                }
            }
        }
    }

    // 2. Conservatively rasterize the union of all source coverage polygons.
    let coverage_masks = rasterize_polygons_to_masks(&all_polygons);

    // 3. Partition deduplicated records into 1°×1° tiles.
    let mut tile_records: BTreeMap<TileCoord, Vec<PoiRecord>> = BTreeMap::new();
    let mut tile_source_ts: BTreeMap<TileCoord, u64> = BTreeMap::new();
    for ranked in dedup.into_values() {
        let Some((tile, _cell)) =
            TileCoord::from_micro(ranked.record.lon_micro, ranked.record.lat_micro)
        else {
            continue;
        };
        tile_records
            .entry(tile)
            .or_default()
            .push(ranked.record.clone());
        let entry = tile_source_ts.entry(tile).or_insert(ranked.source_ts);
        if ranked.source_ts > 0 && (*entry == 0 || ranked.source_ts < *entry) {
            *entry = ranked.source_ts;
        }
    }

    // Union of all tiles that have either coverage cells OR records.
    let mut all_tiles: BTreeMap<TileCoord, CoverageMask> = coverage_masks;
    for &tile in tile_records.keys() {
        all_tiles.entry(tile).or_insert(CoverageMask::EMPTY);
    }

    // 4. Allocate a strictly fresh immutable release directory (never overwrite an existing release!)
    let v1_dir = cfg.output_dir.join("v1");
    let releases_dir = v1_dir.join("releases");
    fs::create_dir_all(&releases_dir)?;
    let release_dir = releases_dir.join(&release_id);
    if let Err(e) = fs::create_dir(&release_dir) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(MapCreatorError::InvalidData(format!(
                "POI release `{release_id}` already exists at {}; releases are immutable",
                release_dir.display()
            )));
        }
        return Err(e.into());
    }
    let tiles_dir = release_dir.join("tiles");
    fs::create_dir_all(&tiles_dir)?;

    let mut manifest_tiles = Vec::with_capacity(all_tiles.len());
    let mut total_records = 0u64;
    let mut present_tiles = 0usize;
    let mut empty_tiles = 0usize;
    let mut total_tile_bytes = 0u64;

    for (tile, coverage) in all_tiles {
        let records = tile_records.remove(&tile).unwrap_or_default();
        let src_ts = tile_source_ts
            .get(&tile)
            .copied()
            .filter(|&t| t > 0)
            .or(min_source_ts);

        if records.is_empty() {
            if !coverage.is_empty() {
                empty_tiles += 1;
                manifest_tiles.push(PoiManifestTile {
                    tile: tile.name(),
                    state: TileState::Empty,
                    records: 0,
                    bytes: 0,
                    crc32: "00000000".to_owned(),
                    coverage: coverage.to_hex(),
                    source_timestamp: src_ts,
                });
            }
            continue;
        }

        let input = BpoiTileInput {
            tile,
            built_at,
            source_timestamp: src_ts.unwrap_or(0),
            coverage,
            records,
            compress: cfg.compress,
        };
        let (encoded, header) = encode_bpoi_tile(&input)?;
        if cfg.verify_tiles {
            let _ = decode_bpoi_tile(&encoded, true)?;
        }

        let tile_path = tiles_dir.join(format!("{}.bpoi", tile.name()));
        write_file_atomic(&tile_path, &encoded)?;

        present_tiles += 1;
        total_records = total_records.saturating_add(u64::from(header.record_count));
        total_tile_bytes = total_tile_bytes.saturating_add(encoded.len() as u64);

        manifest_tiles.push(PoiManifestTile {
            tile: tile.name(),
            state: TileState::Present,
            records: header.record_count,
            bytes: encoded.len() as u32,
            crc32: format!("{:08x}", header.crc32),
            coverage: coverage.to_hex(),
            source_timestamp: src_ts,
        });
    }

    let mut supported_element_types = vec!["node".into(), "way".into()];
    if shards.iter().all(|s| s.include_relations) {
        supported_element_types.push("relation".into());
    }

    let manifest = PoiManifest {
        format_version: BPOI_FORMAT_VERSION,
        release: release_id.clone(),
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint: schema_fingerprint_hex(),
        built_at,
        source_timestamp: min_source_ts,
        supported_element_types,
        categories: PoiCategory::ALL.to_vec(),
        attribution: "© OpenStreetMap contributors (ODbL)".into(),
        sources: sources_meta,
        tiles: manifest_tiles,
    };
    let _ = manifest.validate()?;

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| MapCreatorError::InvalidData(format!("failed serializing manifest: {e}")))?;
    let manifest_path = release_dir.join("manifest.json");
    write_file_atomic(&manifest_path, &manifest_bytes)?;

    let current_pointer_path = if cfg.update_current_pointer {
        let ptr = CurrentReleasePointer {
            format_version: BPOI_FORMAT_VERSION,
            release: release_id.clone(),
            schema_version: CLASSIFICATION_SCHEMA_VERSION,
            schema_fingerprint: schema_fingerprint_hex(),
            updated_at: built_at,
        };
        let ptr_bytes = serde_json::to_vec_pretty(&ptr).map_err(|e| {
            MapCreatorError::InvalidData(format!("failed serializing current.json: {e}"))
        })?;
        let ptr_path = v1_dir.join("current.json");
        write_file_atomic(&ptr_path, &ptr_bytes)?;
        Some(ptr_path)
    } else {
        None
    };

    info!(
        release = %release_id,
        present_tiles,
        empty_tiles,
        total_records,
        total_tile_bytes,
        "published immutable .bpoi release"
    );

    Ok(PoiReleaseResult {
        release_id,
        release_dir,
        manifest_path,
        current_pointer_path,
        manifest,
        total_records,
        present_tiles,
        empty_tiles,
        total_tile_bytes,
    })
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = PUBLISH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{file_name}.{}.{nanos:x}.{seq}.tmp",
        std::process::id()
    ));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

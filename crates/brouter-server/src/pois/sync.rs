//! Acquisition (`fetch`), end-to-end build/publish (`sync`), and pre-built `.bpoi` mirror
//! installation (`download`) pipelines with bounded streaming, retries, CRC32 verification,
//! and atomic file installation.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use brouter_map_creator::{
    PoiExtractConfig, PoiReleaseResult, ReleasePublishConfig, build_poi_release,
    extract_pois_from_pbf,
};
use brouter_mcp::TempFileGuard;
use brouter_pois::{
    CurrentReleasePointer, MAX_STORED_TILE_BYTES, MapBounds, PoiManifest, PoiManifestSnapshot,
    TileCoord, TileState, decode_bpoi_tile, parse_poly_str, required_cells_for_bbox,
};
use reqwest::Client;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::download::build_download_client;
use crate::pois::regions::GeofabrikExtract;

static POI_DL_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const MAX_RETRIES: usize = 3;
const MAX_POLY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_POINTER_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BYTES: usize = 32 * 1024 * 1024;

/// Local paths downloaded for one Geofabrik source extract.
#[derive(Debug, Clone)]
pub struct FetchedExtract {
    pub extract: GeofabrikExtract,
    pub pbf_path: PathBuf,
    pub poly_path: PathBuf,
    pub md5: Option<String>,
    pub pbf_url: String,
    pub pbf_bytes: u64,
    pub reused_existing: bool,
}

/// Downloads a URL to `dest` atomically using a bounded byte cap and retries with backoff.
async fn download_file_bounded(
    client: &Client,
    url: &str,
    dest: &Path,
    max_bytes: u64,
    force: bool,
    max_age_days: u64,
) -> Result<(u64, bool), String> {
    if !force && is_fresh_file(dest, max_age_days) {
        let len = tokio::fs::metadata(dest)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if len > max_bytes {
            return Err(format!(
                "cached file {} ({len} bytes) exceeds configured limit ({max_bytes} bytes)",
                dest.display()
            ));
        }
        return Ok((len, true));
    }

    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| format!("failed creating directory {}: {e}", parent.display()))?;

    let mut last_err = String::new();
    for attempt in 1..=MAX_RETRIES {
        match download_once(client, url, dest, max_bytes).await {
            Ok(bytes) => return Ok((bytes, false)),
            Err(e) => {
                last_err = e;
                if attempt < MAX_RETRIES {
                    let delay = Duration::from_secs(1u64 << attempt);
                    warn!(url, attempt, delay_secs = delay.as_secs(), error = %last_err, "retrying download");
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
    Err(format!(
        "failed downloading {url} after {MAX_RETRIES} attempts: {last_err}"
    ))
}

async fn download_once(
    client: &Client,
    url: &str,
    dest: &Path,
    max_bytes: u64,
) -> Result<u64, String> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    if let Some(cl) = resp.content_length()
        && cl > max_bytes
    {
        return Err(format!(
            "remote file ({cl} bytes) exceeds configured limit ({max_bytes} bytes)"
        ));
    }

    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = POI_DL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{fname}.{}.{nanos:x}.{seq}.tmp",
        std::process::id()
    ));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await
        .map_err(|e| format!("failed creating temp file: {e}"))?;
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let mut total: u64 = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("stream error: {e}"))?
    {
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(format!(
                "downloaded payload exceeded limit ({max_bytes} bytes)"
            ));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write error: {e}"))?;
    }
    file.sync_data()
        .await
        .map_err(|e| format!("fsync error: {e}"))?;
    drop(file);

    tokio::fs::rename(&tmp_path, dest)
        .await
        .map_err(|e| format!("atomic rename failed: {e}"))?;
    guard.disarm();
    Ok(total)
}

fn is_fresh_file(path: &Path, max_age_days: u64) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    if max_age_days == 0 {
        return true;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let max_age = Duration::from_secs(max_age_days.saturating_mul(86_400));
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age <= max_age)
}

/// Fetches a single Geofabrik extract (`.osm.pbf`, `.poly`, and optional `.md5`) into `output_dir`.
pub async fn fetch_geofabrik_extract(
    client: &Client,
    base_url: &str,
    extract: &GeofabrikExtract,
    output_dir: &Path,
    max_pbf_bytes: u64,
    force: bool,
    max_age_days: u64,
) -> Result<FetchedExtract, String> {
    let pbf_url = extract.pbf_url(base_url);
    let poly_url = extract.poly_url(base_url);
    let md5_url = extract.md5_url(base_url);

    let pbf_path = output_dir.join(format!("{}.osm.pbf", extract.id));
    let poly_path = output_dir.join(format!("{}.poly", extract.id));
    let md5_path = output_dir.join(format!("{}.osm.pbf.md5", extract.id));

    info!(extract = %extract.path, url = %poly_url, "fetching coverage .poly");
    let _ = download_file_bounded(client, &poly_url, &poly_path, MAX_POLY_BYTES, force, max_age_days)
        .await?;

    // Optional .md5 sidecar for provenance recording
    let md5 = match download_file_bounded(client, &md5_url, &md5_path, 4096, force, max_age_days).await {
        Ok(_) => fs::read_to_string(&md5_path)
            .ok()
            .and_then(|s| s.split_whitespace().next().map(ToOwned::to_owned)),
        Err(_) => None,
    };

    info!(extract = %extract.path, url = %pbf_url, "fetching .osm.pbf extract");
    let (pbf_bytes, reused_existing) =
        download_file_bounded(client, &pbf_url, &pbf_path, max_pbf_bytes, force, max_age_days)
            .await?;

    Ok(FetchedExtract {
        extract: extract.clone(),
        pbf_path,
        poly_path,
        md5,
        pbf_url,
        pbf_bytes,
        reused_existing,
    })
}

/// End-to-end sync configuration (`brouter pois sync`).
#[derive(Debug, Clone)]
pub struct PoiSyncConfig {
    pub extracts: Vec<GeofabrikExtract>,
    pub geofabrik_base_url: String,
    pub work_dir: PathBuf,
    pub output_dir: PathBuf,
    pub release_id: Option<String>,
    pub max_age_days: u64,
    pub force: bool,
    pub max_pbf_bytes: u64,
    pub keep_pbfs: bool,
    pub include_relations: bool,
    pub verify_tiles: bool,
}

/// Fetches each Geofabrik extract sequentially (bounded disk/RAM), runs 2-pass PBF POI extraction,
/// optionally deletes staging PBFs between regions to keep `/tmp` usage tiny, then merges and
/// publishes one atomic immutable `.bpoi` release.
pub async fn run_poi_sync(cfg: &PoiSyncConfig) -> Result<PoiReleaseResult, String> {
    if cfg.extracts.is_empty() {
        return Err("no extracts configured for POI sync".into());
    }
    let client = build_download_client().map_err(|e| e.to_string())?;
    let staging_dir = cfg.work_dir.join("extracts");
    let spool_dir = cfg.work_dir.join("spool");
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("failed creating {}: {e}", staging_dir.display()))?;
    fs::create_dir_all(&spool_dir)
        .map_err(|e| format!("failed creating {}: {e}", spool_dir.display()))?;

    let mut shards = Vec::with_capacity(cfg.extracts.len());
    for extract in &cfg.extracts {
        let fetched = fetch_geofabrik_extract(
            &client,
            &cfg.geofabrik_base_url,
            extract,
            &staging_dir,
            cfg.max_pbf_bytes,
            cfg.force,
            cfg.max_age_days,
        )
        .await?;

        let poly_raw = fs::read_to_string(&fetched.poly_path)
            .map_err(|e| format!("failed reading {}: {e}", fetched.poly_path.display()))?;
        let poly = parse_poly_str(&poly_raw)
            .map_err(|e| format!("invalid .poly for {}: {e}", extract.id))?;

        let extract_cfg = PoiExtractConfig {
            pbf_path: fetched.pbf_path.clone(),
            source_id: fetched.extract.id.clone(),
            source_url: Some(fetched.pbf_url.clone()),
            source_sha256: None,
            source_md5: fetched.md5.clone(),
            coverage_polygons: vec![poly],
            work_dir: Some(spool_dir.clone()),
            include_relations: cfg.include_relations,
            // The download time is not the OSM snapshot time. An unknown
            // timestamp must not outrank a dated record from another shard.
            fallback_source_timestamp: None,
        };

        let shard = tokio::task::spawn_blocking(move || extract_pois_from_pbf(&extract_cfg))
            .await
            .map_err(|e| format!("extract worker panicked: {e}"))?
            .map_err(|e| format!("extraction failed for {}: {e}", extract.id))?;

        info!(
            source = %extract.id,
            nodes = shard.stats.node_pois,
            ways = shard.stats.way_pois,
            relations = shard.stats.relation_pois,
            "extracted POI shard"
        );
        shards.push(shard);

        if !cfg.keep_pbfs {
            let _ = fs::remove_file(&fetched.pbf_path);
        }
    }

    let mut pub_cfg = ReleasePublishConfig::new(&cfg.output_dir);
    pub_cfg.release_id = cfg.release_id.clone();
    pub_cfg.verify_tiles = cfg.verify_tiles;
    tokio::task::spawn_blocking(move || build_poi_release(&shards, &pub_cfg))
        .await
        .map_err(|e| format!("publish worker panicked: {e}"))?
        .map_err(|e| format!("release publication failed: {e}"))
}

/// Summary returned by [`download_poi_release`].
#[derive(Debug, Clone)]
pub struct PoiDownloadSummary {
    pub release: String,
    pub tiles_downloaded: usize,
    pub tiles_reused: usize,
    pub empty_tiles_recorded: usize,
    pub total_bytes: u64,
}

async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(format!(
            "remote response from {url} ({cl} bytes) exceeds size cap ({max_bytes} bytes)"
        ));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed reading {url}: {e}"))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "remote response from {url} exceeded size cap ({max_bytes} bytes)"
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Downloads a pre-built immutable `.bpoi` v1 release (all tiles or a `--bbox` subset) from a
/// remote mirror (`<base_url>/current.json` -> `<base_url>/releases/<rel>/manifest.json` +
/// verified `.bpoi` tiles) into a strictly immutable local release generation and atomically
/// publishes `v1/current.json`.
pub async fn download_poi_release(
    base_url: &str,
    output_dir: &Path,
    bbox: Option<MapBounds>,
    force: bool,
) -> Result<PoiDownloadSummary, String> {
    let client = build_download_client().map_err(|e| e.to_string())?;
    let base = base_url.trim_end_matches('/');

    // 1. Fetch remote current.json with strict streaming byte cap
    let ptr_url = format!("{base}/current.json");
    let ptr_resp = client
        .get(&ptr_url)
        .send()
        .await
        .map_err(|e| format!("failed fetching {ptr_url}: {e}"))?;
    if !ptr_resp.status().is_success() {
        return Err(format!(
            "GET {ptr_url} returned HTTP {}",
            ptr_resp.status().as_u16()
        ));
    }
    let ptr_bytes = read_response_bytes_bounded(ptr_resp, &ptr_url, MAX_POINTER_BYTES).await?;
    let ptr: CurrentReleasePointer = serde_json::from_slice(&ptr_bytes)
        .map_err(|e| format!("invalid remote current.json: {e}"))?;
    if ptr.release.is_empty()
        || ptr.release.contains('/')
        || ptr.release.contains('\\')
        || ptr.release.contains("..")
    {
        return Err(format!("unsafe remote release id `{}`", ptr.release));
    }

    // 2. Fetch and validate remote manifest.json with strict streaming byte cap & pointer check
    let manifest_url = format!("{base}/releases/{}/manifest.json", ptr.release);
    let manifest_resp = client
        .get(&manifest_url)
        .send()
        .await
        .map_err(|e| format!("failed fetching {manifest_url}: {e}"))?;
    if !manifest_resp.status().is_success() {
        return Err(format!(
            "GET {manifest_url} returned HTTP {}",
            manifest_resp.status().as_u16()
        ));
    }
    let manifest_bytes =
        read_response_bytes_bounded(manifest_resp, &manifest_url, MAX_MANIFEST_BYTES).await?;
    let remote_manifest: PoiManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| format!("invalid remote manifest.json: {e}"))?;
    if remote_manifest.release != ptr.release {
        return Err(format!(
            "remote manifest release `{}` does not match current.json pointer `{}`",
            remote_manifest.release, ptr.release
        ));
    }
    if remote_manifest.format_version != ptr.format_version {
        return Err(format!(
            "remote manifest format_version {} does not match pointer {}",
            remote_manifest.format_version, ptr.format_version
        ));
    }
    let snapshot = PoiManifestSnapshot::from_manifest(remote_manifest.clone())
        .map_err(|e| format!("incompatible or invalid remote manifest: {e}"))?;

    // Determine target tiles (either filtered to --bbox or the entire release)
    let filter_set: Option<BTreeSet<TileCoord>> = bbox.map(|b| {
        required_cells_for_bbox(b)
            .into_keys()
            .collect::<BTreeSet<_>>()
    });

    // Allocate a fresh immutable local release generation so re-downloading with a different
    // `--bbox` subset or `--force` NEVER mutates a live release directory in place!
    let v1_dir = output_dir.join("v1");
    let releases_dir = v1_dir.join("releases");
    tokio::fs::create_dir_all(&releases_dir)
        .await
        .map_err(|e| format!("failed creating {}: {e}", releases_dir.display()))?;

    let mut local_release_id = ptr.release.clone();
    let mut release_dir = releases_dir.join(&local_release_id);
    if release_dir.exists() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = POI_DL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        local_release_id = format!("{}-g{nanos:x}-{seq}", ptr.release);
        release_dir = releases_dir.join(&local_release_id);
    }
    tokio::fs::create_dir(&release_dir)
        .await
        .map_err(|e| format!("failed creating immutable release {}: {e}", release_dir.display()))?;
    let tiles_dir = release_dir.join("tiles");
    tokio::fs::create_dir_all(&tiles_dir)
        .await
        .map_err(|e| format!("failed creating {}: {e}", tiles_dir.display()))?;

    // Locate any previously active release directory to reuse identical verified tiles without
    // re-downloading over the network.
    let prev_tiles_dir = fs::read(v1_dir.join("current.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<CurrentReleasePointer>(&b).ok())
        .filter(|p| !p.release.contains('/') && !p.release.contains('\\') && !p.release.contains(".."))
        .map(|p| releases_dir.join(p.release).join("tiles"));

    let mut local_entries = Vec::new();
    let mut tiles_downloaded = 0usize;
    let mut tiles_reused = 0usize;
    let mut empty_tiles_recorded = 0usize;
    let mut total_bytes = 0u64;

    for (coord, (entry, mask)) in &snapshot.tiles {
        if let Some(allowed) = &filter_set
            && !allowed.contains(coord)
        {
            continue;
        }
        match entry.state {
            TileState::Empty => {
                empty_tiles_recorded += 1;
                local_entries.push(entry.clone());
            }
            TileState::Present => {
                let tile_name = coord.name();
                let dest = tiles_dir.join(format!("{tile_name}.bpoi"));
                let expected_crc = entry.parsed_crc32().map_err(|e| e.to_string())?;

                if !force
                    && let Some(prev_dir) = &prev_tiles_dir
                    && let prev_path = prev_dir.join(format!("{tile_name}.bpoi"))
                    && prev_path.is_file()
                    && let Ok(existing) = super::store::read_tile_bytes(&prev_path)
                    && existing.len() == entry.bytes as usize
                    && let Ok(decoded) = decode_bpoi_tile(&existing, false)
                    && decoded.tile == *coord
                    && decoded.coverage == *mask
                    && decoded.header.crc32 == expected_crc
                    && decoded.header.record_count == entry.records
                {
                    if fs::hard_link(&prev_path, &dest).is_err() {
                        write_atomic_async(&dest, &existing).await?;
                    }
                    tiles_reused += 1;
                    total_bytes = total_bytes.saturating_add(existing.len() as u64);
                    local_entries.push(entry.clone());
                    continue;
                }

                let tile_url = format!("{base}/releases/{}/tiles/{tile_name}.bpoi", ptr.release);
                let (bytes, _) = download_file_bounded(
                    &client,
                    &tile_url,
                    &dest,
                    (MAX_STORED_TILE_BYTES + 80) as u64,
                    true,
                    0,
                )
                .await?;

                // Strict verification after download
                let raw = super::store::read_tile_bytes(&dest)
                    .map_err(|e| format!("failed reading downloaded tile {tile_name}: {e}"))?;
                let decoded = decode_bpoi_tile(&raw, false).map_err(|e| {
                    let _ = fs::remove_file(&dest);
                    format!("downloaded tile {tile_name} failed verification: {e}")
                })?;
                if decoded.tile != *coord
                    || decoded.coverage != *mask
                    || raw.len() != entry.bytes as usize
                    || decoded.header.crc32 != expected_crc
                    || decoded.header.record_count != entry.records
                {
                    let _ = fs::remove_file(&dest);
                    return Err(format!(
                        "downloaded tile {tile_name} does not match manifest identity, coverage, length, CRC or record count"
                    ));
                }

                tiles_downloaded += 1;
                total_bytes = total_bytes.saturating_add(bytes);
                local_entries.push(entry.clone());
            }
        }
    }

    // Write local manifest reflecting ONLY the tiles actually installed under `local_release_id`.
    let mut local_manifest = remote_manifest;
    local_manifest.release = local_release_id.clone();
    local_manifest.tiles = local_entries;
    local_manifest
        .validate()
        .map_err(|e| format!("local manifest validation failed: {e}"))?;

    let local_manifest_bytes = serde_json::to_vec_pretty(&local_manifest)
        .map_err(|e| format!("manifest serialize error: {e}"))?;
    write_atomic_async(&release_dir.join("manifest.json"), &local_manifest_bytes).await?;

    let mut local_ptr = ptr;
    local_ptr.release = local_release_id.clone();
    let local_ptr_bytes =
        serde_json::to_vec_pretty(&local_ptr).map_err(|e| format!("pointer serialize error: {e}"))?;
    write_atomic_async(&v1_dir.join("current.json"), &local_ptr_bytes).await?;

    Ok(PoiDownloadSummary {
        release: local_release_id,
        tiles_downloaded,
        tiles_reused,
        empty_tiles_recorded,
        total_bytes,
    })
}

async fn write_atomic_async(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = POI_DL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{fname}.{}.{nanos:x}.{seq}.tmp",
        std::process::id()
    ));
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await
        .map_err(|e| format!("failed creating {}: {e}", tmp.display()))?;
    let mut guard = TempFileGuard::new(tmp.clone());
    f.write_all(bytes)
        .await
        .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
    f.sync_data()
        .await
        .map_err(|e| format!("failed fsync {}: {e}", tmp.display()))?;
    drop(f);
    tokio::fs::rename(&tmp, dest)
        .await
        .map_err(|e| format!("failed renaming to {}: {e}", dest.display()))?;
    guard.disarm();
    Ok(())
}

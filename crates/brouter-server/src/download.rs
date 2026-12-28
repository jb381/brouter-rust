//! `.rd5` segment downloader (`brouter download`) and optional on-demand auto-download
//! wrapper (`--auto-download`) with atomic writes, strict streaming CRC32 verification,
//! bounded download concurrency, and per-tile singleflight.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use brouter_mapaccess::{
    FileSegmentReader, FileSegmentSource, OsmFile, PhysicalFile, SegmentBounds, SegmentReader,
    SegmentSource, SubTileBytes, parse_segment_name, segment_base_name,
};
use brouter_mcp::TempFileGuard;
use brouter_util::crc32_update;
use reqwest::Client;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, oneshot};
use tracing::{info, warn};

/// Default official BRouter 5°×5° `.rd5` tile mirror.
pub const DEFAULT_SEGMENTS_BASE_URL: &str = "https://brouter.de/brouter/segments4";

const MAX_RD5_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB safety cap per 5°×5° tile
const MAX_BBOX_TILES: usize = 64;
const NEGATIVE_CACHE_NOT_FOUND_TTL: Duration = Duration::from_secs(300);
const NEGATIVE_CACHE_TRANSIENT_TTL: Duration = Duration::from_secs(15);
const NEGATIVE_CACHE_MAX_ENTRIES: usize = 512;
const MAX_CONCURRENT_AUTO_DOWNLOADS: usize = 2;
const MAX_IN_FLIGHT_AUTO_DOWNLOADS: usize = 32;
const AUTO_DOWNLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_DOWNLOAD_POLL_SLICE: Duration = Duration::from_millis(250);
const VERIFY_BUF_SIZE: usize = 64 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;

static DOWNLOAD_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("invalid tile name `{0}`: expected canonical 5-degree tile like E10_N50 or W5_S10")]
    InvalidTileName(String),
    #[error("invalid bounding box: {0}")]
    InvalidBbox(String),
    #[error("tile `{tile}` not found at {url} (HTTP 404)")]
    NotFound { tile: String, url: String },
    #[error("HTTP request for `{tile}` failed: {detail}")]
    Http { tile: String, detail: String },
    #[error("downloaded tile `{tile}` failed CRC32 integrity check: {detail}")]
    Corrupt { tile: String, detail: String },
    #[error("tile `{tile}` exceeded maximum allowed size ({MAX_RD5_BYTES} bytes)")]
    TooLarge { tile: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of downloading a single `.rd5` tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadOutcome {
    Downloaded { path: PathBuf, bytes: u64 },
    AlreadyExists(PathBuf),
}

/// Validates and canonicalizes a 5°×5° segment tile name (e.g. `"E10_N50"` or `"E10_N50.rd5"`),
/// returning the canonical base name without `.rd5`.
pub fn validate_tile_name(raw: &str) -> Result<String, DownloadError> {
    let trimmed = raw.trim();
    let base = trimmed.strip_suffix(".rd5").unwrap_or(trimmed);
    let Some((lon, lat)) = parse_segment_name(base) else {
        return Err(DownloadError::InvalidTileName(raw.to_owned()));
    };
    if lon.rem_euclid(5) != 0
        || lat.rem_euclid(5) != 0
        || !(-180..180).contains(&lon)
        || !(-90..90).contains(&lat)
    {
        return Err(DownloadError::InvalidTileName(raw.to_owned()));
    }
    let canonical = segment_base_name(lon + 180, lat + 90);
    if canonical != base {
        return Err(DownloadError::InvalidTileName(raw.to_owned()));
    }
    Ok(canonical)
}

/// Parses a `min_lon,min_lat,max_lon,max_lat` bounding box string and computes all 5°×5° tiles
/// covering it (sorted, deduplicated, capped at 64 tiles).
pub fn parse_bbox_tiles(bbox_str: &str) -> Result<Vec<String>, DownloadError> {
    let parts: Vec<&str> = bbox_str.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(DownloadError::InvalidBbox(
            "expected 4 comma-separated numbers: min_lon,min_lat,max_lon,max_lat".into(),
        ));
    }
    let nums: Result<Vec<f64>, _> = parts.iter().map(|s| s.parse::<f64>()).collect();
    let nums = nums.map_err(|e| DownloadError::InvalidBbox(format!("invalid float: {e}")))?;
    tiles_for_bbox(nums[0], nums[1], nums[2], nums[3])
}

/// Computes all canonical 5°×5° tile base names intersecting `[min_lon, max_lon] × [min_lat, max_lat]`.
pub fn tiles_for_bbox(
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
) -> Result<Vec<String>, DownloadError> {
    if ![min_lon, min_lat, max_lon, max_lat]
        .iter()
        .all(|v| v.is_finite())
    {
        return Err(DownloadError::InvalidBbox(
            "coordinates must be finite".into(),
        ));
    }
    if !(-180.0..=180.0).contains(&min_lon)
        || !(-180.0..=180.0).contains(&max_lon)
        || !(-90.0..=90.0).contains(&min_lat)
        || !(-90.0..=90.0).contains(&max_lat)
    {
        return Err(DownloadError::InvalidBbox(
            "lon must be in [-180, 180] and lat in [-90, 90]".into(),
        ));
    }
    if min_lon > max_lon || min_lat > max_lat {
        return Err(DownloadError::InvalidBbox(
            "min_lon must be <= max_lon and min_lat <= max_lat".into(),
        ));
    }

    let eff_max_lon = if max_lon > min_lon && (max_lon % 5.0 == 0.0) {
        max_lon - 1e-9
    } else {
        max_lon
    };
    let eff_max_lat = if max_lat > min_lat && (max_lat % 5.0 == 0.0) {
        max_lat - 1e-9
    } else {
        max_lat
    };

    let lon_start = (min_lon.floor() as i32).clamp(-180, 175).div_euclid(5) * 5;
    let lon_end = (eff_max_lon.floor() as i32).clamp(-180, 175).div_euclid(5) * 5;
    let lat_start = (min_lat.floor() as i32).clamp(-90, 85).div_euclid(5) * 5;
    let lat_end = (eff_max_lat.floor() as i32).clamp(-90, 85).div_euclid(5) * 5;

    let mut tiles = Vec::new();
    let mut lon = lon_start;
    while lon <= lon_end {
        let mut lat = lat_start;
        while lat <= lat_end {
            tiles.push(segment_base_name(lon + 180, lat + 90));
            if tiles.len() > MAX_BBOX_TILES {
                return Err(DownloadError::InvalidBbox(format!(
                    "bounding box covers more than {MAX_BBOX_TILES} tiles; narrow the area or list tiles explicitly"
                )));
            }
            lat += 5;
        }
        lon += 5;
    }
    Ok(tiles)
}

/// Builds a shared `reqwest::Client` configured for downloading `.rd5` tiles.
pub fn build_download_client() -> Result<Client, DownloadError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECT_HOPS {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last()
                && prev.scheme().eq_ignore_ascii_case("https")
                && !attempt.url().scheme().eq_ignore_ascii_case("https")
            {
                return attempt.error("refusing HTTPS to HTTP redirect downgrade");
            }
            attempt.follow()
        }))
        .user_agent(format!(
            "brouter-rust/{} (+https://github.com/jb381/brouter-rust)",
            env!("BROUTER_BUILD_VERSION")
        ))
        .build()
        .map_err(|e| DownloadError::Http {
            tile: "client".to_owned(),
            detail: e.to_string(),
        })
}

/// Downloads a single 5°×5° `.rd5` tile into `output_dir`, performs strict streaming CRC32 and
/// container-boundary verification on a dedicated verifier thread, and publishes it atomically
/// (using atomic no-clobber linking when `force == false`).
pub async fn download_tile(
    client: &Client,
    base_url: &str,
    output_dir: &Path,
    tile_raw: &str,
    force: bool,
) -> Result<DownloadOutcome, DownloadError> {
    let tile = validate_tile_name(tile_raw)?;
    tokio::fs::create_dir_all(output_dir).await?;
    let final_path = output_dir.join(format!("{tile}.rd5"));
    if !force
        && tokio::fs::metadata(&final_path)
            .await
            .is_ok_and(|m| m.is_file())
    {
        return Ok(DownloadOutcome::AlreadyExists(final_path));
    }

    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{tile}.rd5");
    info!(tile = %tile, url = %url, "downloading .rd5 segment tile");

    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| DownloadError::Http {
            tile: tile.clone(),
            detail: e.to_string(),
        })?;

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Err(DownloadError::NotFound { tile, url });
    }
    if !status.is_success() {
        return Err(DownloadError::Http {
            tile,
            detail: format!("HTTP {}", status.as_u16()),
        });
    }
    if let Some(cl) = resp.content_length()
        && cl > MAX_RD5_BYTES
    {
        return Err(DownloadError::TooLarge { tile });
    }

    let seq = DOWNLOAD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = output_dir.join(format!(".{tile}.rd5.{}.{}.tmp", std::process::id(), seq));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await?;
    // Arm temp cleanup only after exclusive creation succeeds
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let mut total_bytes: u64 = 0;
    while let Some(chunk) = resp.chunk().await.map_err(|e| DownloadError::Http {
        tile: tile.clone(),
        detail: e.to_string(),
    })? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > MAX_RD5_BYTES {
            return Err(DownloadError::TooLarge { tile });
        }
        file.write_all(&chunk).await?;
    }
    file.sync_data().await?;
    drop(file);

    // Run strict streaming CRC32 verification on a dedicated OS thread so it never contends with
    // Tokio's blocking pool used by routing workers.
    let verify_path = tmp_path.clone();
    let tile_for_verify = tile.clone();
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name(format!("rd5-verify-{tile}"))
        .spawn(move || {
            let res = verify_rd5_file_strict(&verify_path, &tile_for_verify);
            let _ = tx.send(res);
        })
        .map_err(|e| DownloadError::Corrupt {
            tile: tile.clone(),
            detail: format!("failed spawning verifier thread: {e}"),
        })?;
    rx.await.map_err(|_| DownloadError::Corrupt {
        tile: tile.clone(),
        detail: "verifier thread terminated unexpectedly".to_owned(),
    })??;

    if force {
        tokio::fs::rename(&tmp_path, &final_path).await?;
        guard.disarm();
    } else {
        match tokio::fs::hard_link(&tmp_path, &final_path).await {
            Ok(()) => {
                // TempFileGuard removes the temporary link alias on drop
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(DownloadOutcome::AlreadyExists(final_path));
            }
            Err(e) => return Err(DownloadError::Io(e)),
        }
    }

    info!(tile = %tile, bytes = total_bytes, path = %final_path.display(), "verified and installed .rd5 segment");
    Ok(DownloadOutcome::Downloaded {
        path: final_path,
        bytes: total_bytes,
    })
}

/// Strictly validates a downloaded `.rd5` container:
/// - Requires top-level CRC32 trailer metadata (rejects trailerless legacy containers).
/// - Requires exact file boundary with zero unchecked trailing bytes.
/// - Verifies every 1°×1° sub-file index header CRC and exact sub-file boundaries.
/// - Streams every micro-tile block CRC through a fixed 64 KiB buffer (no giant allocations).
fn verify_rd5_file_strict(path: &Path, tile: &str) -> Result<(), DownloadError> {
    let reader = Arc::new(FileSegmentReader::open(path).map_err(|e| DownloadError::Corrupt {
        tile: tile.to_owned(),
        detail: e.to_string(),
    })?);
    let file_len = reader.len();
    let pf = PhysicalFile::open(Arc::clone(&reader) as Arc<dyn SegmentReader>, None).map_err(
        |e| DownloadError::Corrupt {
            tile: tile.to_owned(),
            detail: e.to_string(),
        },
    )?;

    // Require CRC trailer metadata on downloaded files
    if pf.file_header_crcs.is_none() {
        return Err(DownloadError::Corrupt {
            tile: tile.to_owned(),
            detail: "missing required CRC32 trailer metadata".to_owned(),
        });
    }

    // Verify exact trailer length (112 bytes base or 113 bytes with elevation_type byte)
    let pos = pf.file_index[24];
    let trailer_bytes = file_len.saturating_sub(pos);
    if trailer_bytes != 112 && trailer_bytes != 113 {
        return Err(DownloadError::Corrupt {
            tile: tile.to_owned(),
            detail: format!("unexpected trailing bytes: got {trailer_bytes}, expected 112 or 113"),
        });
    }

    let mut stream_file = File::open(path)?;
    let mut buf = vec![0u8; VERIFY_BUF_SIZE];
    let mut crc_tail = [0u8; 4];

    for lon_idx in 0..5i32 {
        for lat_idx in 0..5i32 {
            let sub_idx = (lon_idx * 5 + lat_idx) as usize;
            let sub_start = if sub_idx == 0 {
                200
            } else {
                pf.file_index[sub_idx - 1]
            };
            let sub_end = pf.file_index[sub_idx];
            if sub_end == sub_start {
                continue;
            }

            let osmf = OsmFile::open(&pf, lon_idx, lat_idx).map_err(|e| DownloadError::Corrupt {
                tile: tile.to_owned(),
                detail: e.to_string(),
            })?;
            let (start_pos, pos_idx) = osmf.sub_tile_layout();
            if pos_idx.is_empty() {
                return Err(DownloadError::Corrupt {
                    tile: tile.to_owned(),
                    detail: format!("sub-file {sub_idx} has empty position index"),
                });
            }
            let expected_sub_len = sub_end
                .checked_sub(start_pos)
                .ok_or_else(|| DownloadError::Corrupt {
                    tile: tile.to_owned(),
                    detail: format!("sub-file {sub_idx} start_pos past end"),
                })?;
            let last_rel = u64::from(*pos_idx.last().unwrap_or(&0));
            if last_rel != expected_sub_len {
                return Err(DownloadError::Corrupt {
                    tile: tile.to_owned(),
                    detail: format!(
                        "sub-file {sub_idx} has unchecked trailing bytes ({last_rel} != {expected_sub_len})"
                    ),
                });
            }

            let mut prev_rel = (pos_idx.len() * 4) as u64;
            for (tile_i, &rel_end_u32) in pos_idx.iter().enumerate() {
                let rel_end = u64::from(rel_end_u32);
                if rel_end < prev_rel {
                    return Err(DownloadError::Corrupt {
                        tile: tile.to_owned(),
                        detail: format!("non-monotonic tile offset in sub-file {sub_idx}:{tile_i}"),
                    });
                }
                let block_len = rel_end - prev_rel;
                let block_offset = start_pos + prev_rel;
                prev_rel = rel_end;

                if block_len == 0 {
                    continue;
                }
                if block_len < 4 {
                    return Err(DownloadError::Corrupt {
                        tile: tile.to_owned(),
                        detail: format!(
                            "sub-tile {sub_idx}:{tile_i} too short ({block_len} bytes)"
                        ),
                    });
                }

                // Stream CRC32 over payload (`block_len - 4` bytes) in 64 KiB chunks
                stream_file.seek(SeekFrom::Start(block_offset))?;
                let mut remaining = block_len - 4;
                let mut crc = 0xffff_ffffu32;
                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    stream_file.read_exact(&mut buf[..to_read])?;
                    crc = crc32_update(crc, &buf[..to_read]);
                    remaining -= to_read as u64;
                }
                stream_file.read_exact(&mut crc_tail)?;
                let stored_crc = i32::from_be_bytes(crc_tail);
                if ((crc as i32) ^ 2) != stored_crc {
                    return Err(DownloadError::Corrupt {
                        tile: tile.to_owned(),
                        detail: format!("CRC mismatch in sub-file {sub_idx} tile {tile_i}"),
                    });
                }
            }
        }
    }

    Ok(())
}

type TileCompletion = Arc<(Mutex<Option<Result<(), String>>>, Condvar)>;
type InFlightMap = HashMap<String, TileCompletion>;

/// [`SegmentSource`] wrapper around [`FileSegmentSource`] that automatically downloads missing
/// 5°×5° `.rd5` tiles on demand with bounded download concurrency, per-tile singleflight,
/// bounded caller waits, and strict streaming CRC32 verification.
///
/// Designed to be invoked from synchronous routing worker threads (such as `tokio::task::spawn_blocking`);
/// waiting callers block on a bounded `Condvar` while the actual HTTP download runs asynchronously
/// on the configured Tokio runtime.
pub struct DownloadOnDemandSegmentSource {
    inner: Arc<FileSegmentSource>,
    base_url: String,
    client: Client,
    runtime: tokio::runtime::Handle,
    download_slots: Arc<Semaphore>,
    in_flight: Arc<Mutex<InFlightMap>>,
    negative_cache: Arc<Mutex<HashMap<String, Instant>>>,
}

impl std::fmt::Debug for DownloadOnDemandSegmentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadOnDemandSegmentSource")
            .field("primary_dir", &self.inner.primary_dir())
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl DownloadOnDemandSegmentSource {
    pub fn new(
        inner: Arc<FileSegmentSource>,
        base_url: impl Into<String>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, DownloadError> {
        Ok(Self {
            inner,
            base_url: base_url.into(),
            client: build_download_client()?,
            runtime,
            download_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_AUTO_DOWNLOADS)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            negative_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn is_negatively_cached(&self, tile: &str) -> bool {
        let Ok(mut cache) = self.negative_cache.lock() else {
            return false;
        };
        if let Some(&expires_at) = cache.get(tile) {
            if Instant::now() < expires_at {
                return true;
            }
            cache.remove(tile);
        }
        false
    }

    fn mark_negative(cache_mtx: &Mutex<HashMap<String, Instant>>, tile: &str, ttl: Duration) {
        if let Ok(mut cache) = cache_mtx.lock() {
            let now = Instant::now();
            if cache.len() >= NEGATIVE_CACHE_MAX_ENTRIES && !cache.contains_key(tile) {
                cache.retain(|_, expires_at| now < *expires_at);
                if cache.len() >= NEGATIVE_CACHE_MAX_ENTRIES
                    && let Some(earliest_key) = cache
                        .iter()
                        .min_by_key(|(_, exp)| **exp)
                        .map(|(k, _)| k.clone())
                {
                    cache.remove(&earliest_key);
                }
            }
            cache.insert(tile.to_owned(), now + ttl);
        }
    }

    fn get_or_spawn_download(&self, tile: &str) -> Option<TileCompletion> {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(comp) = map.get(tile) {
            return Some(Arc::clone(comp));
        }
        if map.len() >= MAX_IN_FLIGHT_AUTO_DOWNLOADS {
            warn!(tile = %tile, limit = MAX_IN_FLIGHT_AUTO_DOWNLOADS, "in-flight .rd5 download limit reached");
            return None;
        }
        let comp: TileCompletion = Arc::new((Mutex::new(None), Condvar::new()));
        map.insert(tile.to_owned(), Arc::clone(&comp));
        drop(map);

        let tile_owned = tile.to_owned();
        let client = self.client.clone();
        let base_url = self.base_url.clone();
        let dir = self.inner.primary_dir().to_path_buf();
        let slots = Arc::clone(&self.download_slots);
        let in_flight = Arc::clone(&self.in_flight);
        let negative_cache = Arc::clone(&self.negative_cache);
        let comp_worker = Arc::clone(&comp);

        struct InFlightGuard {
            tile: String,
            in_flight: Arc<Mutex<HashMap<String, TileCompletion>>>,
            comp: TileCompletion,
            completed: bool,
        }

        impl InFlightGuard {
            fn finish(mut self, result: Result<(), String>) {
                let (mtx, cvar) = &*self.comp;
                {
                    let mut guard = mtx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard = Some(result);
                    cvar.notify_all();
                }
                let mut map = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.remove(&self.tile);
                self.completed = true;
            }
        }

        impl Drop for InFlightGuard {
            fn drop(&mut self) {
                if self.completed {
                    return;
                }
                let (mtx, cvar) = &*self.comp;
                {
                    let mut guard = mtx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.is_none() {
                        *guard = Some(Err("on-demand download task aborted".to_owned()));
                    }
                    cvar.notify_all();
                }
                let mut map = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.remove(&self.tile);
            }
        }

        let inflight_guard = InFlightGuard {
            tile: tile_owned.clone(),
            in_flight,
            comp: comp_worker,
            completed: false,
        };

        self.runtime.spawn(async move {
            let inflight_guard = inflight_guard;
            let outcome = match slots.acquire_owned().await {
                Ok(_permit) => match download_tile(&client, &base_url, &dir, &tile_owned, false).await {
                    Ok(_) => Ok(()),
                    Err(e) => {
                        let ttl = match e {
                            DownloadError::NotFound { .. } => NEGATIVE_CACHE_NOT_FOUND_TTL,
                            _ => NEGATIVE_CACHE_TRANSIENT_TTL,
                        };
                        Err((e.to_string(), ttl))
                    }
                },
                Err(_) => Err(("download executor shut down".to_owned(), NEGATIVE_CACHE_TRANSIENT_TTL)),
            };
            let stored = match outcome {
                Ok(()) => Ok(()),
                Err((err, ttl)) => {
                    warn!(tile = %tile_owned, error = %err, ttl_secs = ttl.as_secs(), "on-demand .rd5 download failed");
                    Self::mark_negative(&negative_cache, &tile_owned, ttl);
                    Err(err)
                }
            };
            inflight_guard.finish(stored);
        });

        Some(comp)
    }

    fn ensure_tile(&self, base_name: &str) {
        let Ok(tile) = validate_tile_name(base_name) else {
            return;
        };
        if self.is_negatively_cached(&tile) {
            return;
        }
        let Some(comp) = self.get_or_spawn_download(&tile) else {
            return;
        };
        let (mtx, cvar) = &*comp;
        let deadline = Instant::now() + AUTO_DOWNLOAD_WAIT_TIMEOUT;
        let mut guard = mtx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(AUTO_DOWNLOAD_POLL_SLICE);
            let (next_guard, _) = cvar
                .wait_timeout(guard, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

impl SegmentSource for DownloadOnDemandSegmentSource {
    fn open_segment(
        &self,
        base_name: &str,
    ) -> brouter_mapaccess::Result<Option<Arc<dyn SegmentReader>>> {
        if let Some(reader) = self.inner.open_segment(base_name)? {
            return Ok(Some(reader));
        }
        self.ensure_tile(base_name);
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn open_physical_file(
        &self,
        base_name: &str,
        expected_lookup_version: Option<i16>,
    ) -> brouter_mapaccess::Result<Option<Arc<PhysicalFile>>> {
        if let Some(pf) = self
            .inner
            .open_physical_file(base_name, expected_lookup_version)?
        {
            return Ok(Some(pf));
        }
        self.ensure_tile(base_name);
        self.inner
            .open_physical_file(base_name, expected_lookup_version)
    }

    fn open_osm_file(
        &self,
        lon_degree: i32,
        lat_degree: i32,
        expected_lookup_version: Option<i16>,
    ) -> brouter_mapaccess::Result<Option<Arc<OsmFile>>> {
        if let Some(osmf) =
            self.inner
                .open_osm_file(lon_degree, lat_degree, expected_lookup_version)?
        {
            return Ok(Some(osmf));
        }
        let base = segment_base_name(lon_degree, lat_degree);
        self.ensure_tile(&base);
        self.inner
            .open_osm_file(lon_degree, lat_degree, expected_lookup_version)
    }

    fn read_verified_sub_tile(
        &self,
        osmf: &Arc<OsmFile>,
        sub_idx: usize,
    ) -> brouter_mapaccess::Result<Option<Arc<SubTileBytes>>> {
        self.inner.read_verified_sub_tile(osmf, sub_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_name_and_bbox_validation() {
        assert_eq!(validate_tile_name("E10_N50").unwrap(), "E10_N50");
        assert_eq!(validate_tile_name("W5_S10.rd5").unwrap(), "W5_S10");
        assert!(validate_tile_name("E3_N50").is_err());
        assert!(validate_tile_name("E05_N50").is_err());
        assert!(validate_tile_name("../E5_N50").is_err());
        assert!(validate_tile_name("E180_N50").is_err());
        // Must not panic on i32::MIN or signed magnitudes
        assert!(validate_tile_name("W-2147483648_N0").is_err());
        assert!(validate_tile_name("W+5_N50").is_err());

        // Exact 5x5 boundary yields a single tile
        assert_eq!(tiles_for_bbox(5.0, 50.0, 10.0, 55.0).unwrap(), vec!["E5_N50"]);
        // Dreieich spans N45 and N50 at E5
        assert_eq!(
            tiles_for_bbox(8.5, 49.9, 8.8, 50.1).unwrap(),
            vec!["E5_N45", "E5_N50"]
        );
        // Point bbox on boundary
        assert_eq!(
            tiles_for_bbox(10.0, 50.0, 10.0, 50.0).unwrap(),
            vec!["E10_N50"]
        );
        // Rejects inverted or oversized bbox
        assert!(tiles_for_bbox(10.0, 50.0, 5.0, 55.0).is_err());
        assert!(tiles_for_bbox(-180.0, -90.0, 180.0, 90.0).is_err());
    }
}

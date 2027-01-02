//! `.rd5` segment downloader (`brouter download`) and optional on-demand auto-download
//! wrapper (`--auto-download`) with atomic writes, strict streaming CRC32 verification,
//! bounded download concurrency, and per-tile singleflight.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use brouter_mapaccess::io_context::{
    current_request_aborted, current_request_cancelled, current_request_deadline,
    current_request_expired, signal_request_cancelled, with_yielded_permit,
};
use brouter_mapaccess::{
    DecodedTile,
    FileSegmentSource, OsmFile, PhysicalFile, SegmentBounds, SegmentReader, SegmentSource,
    parse_canonical_segment_name, segment_base_name,
};
use brouter_service::TempFileGuard;
use brouter_util::{crc32, crc32_update};
use reqwest::Client;
use thiserror::Error;
use tokio::io::{AsyncWriteExt, BufWriter};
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
const MAX_AUTO_DOWNLOAD_WAITERS: usize = 32;
const AUTO_DOWNLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_DOWNLOAD_POLL_SLICE: Duration = Duration::from_millis(25);
const IO_BUF_SIZE: usize = 256 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const MAX_DOWNLOAD_RETRIES: usize = 3;
const RETRY_BASE_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(15);
const AUTO_DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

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
    UpToDate(PathBuf),
}

/// Options controlling conditional requests and retry backoff for [`download_tile_with_options`].
#[derive(Debug, Clone, Copy)]
pub struct DownloadOptions {
    /// Re-download and atomically replace existing files unconditionally.
    pub force: bool,
    /// Send `If-Modified-Since` for existing files and replace atomically on `200 OK`.
    pub update: bool,
    /// Maximum retry attempts on transient HTTP or transport errors.
    pub max_retries: usize,
    /// Base delay for exponential backoff between retry attempts.
    pub retry_base_backoff: Duration,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            force: false,
            update: false,
            max_retries: MAX_DOWNLOAD_RETRIES,
            retry_base_backoff: RETRY_BASE_BACKOFF,
        }
    }
}

/// Formats a `SystemTime` as an RFC 9110 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`).
pub fn format_http_date(time: std::time::SystemTime) -> Option<String> {
    let secs = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let days = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    // 1970-01-01 was a Thursday (index 4 when Sunday = 0).
    let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        [(days + 4).rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    Some(format!(
        "{weekday}, {day:02} {month_name} {year:04} {hour:02}:{min:02}:{sec:02} GMT"
    ))
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Parses an RFC 9110 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into a `SystemTime`.
pub fn parse_http_date(raw: &str) -> Option<std::time::SystemTime> {
    let s = raw.trim();
    if s.len() != 29 || !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if &b[3..5] != b", " || b[7] != b' ' || b[11] != b' ' || b[16] != b' '
        || b[19] != b':' || b[22] != b':' || &b[25..29] != b" GMT"
    {
        return None;
    }
    let weekday = &s[0..3];
    if !matches!(weekday, "Sun" | "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat") {
        return None;
    }
    let day: u32 = s[5..7].parse().ok()?;
    let month: u32 = match &s[8..11] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = s[12..16].parse().ok()?;
    if year < 1970 {
        return None;
    }
    let hour: u64 = s[17..19].parse().ok()?;
    let min: u64 = s[20..22].parse().ok()?;
    let sec: u64 = s[23..25].parse().ok()?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    std::time::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// Howard Hinnant's `days_from_civil`: converts `(year, month 1..=12, day 1..=31)` to days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

fn parse_retry_after(header_value: &str) -> Option<Duration> {
    let secs: u64 = header_value.trim().parse().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

fn retry_delay(attempt: usize, base_backoff: Duration, retry_after: Option<&str>) -> Duration {
    if let Some(delay) = retry_after.and_then(parse_retry_after) {
        return delay;
    }
    let shift = u32::try_from(attempt).unwrap_or(u32::MAX);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base_backoff.saturating_mul(factor).min(MAX_RETRY_AFTER)
}

/// Validates and canonicalizes a 5°×5° segment tile name (e.g. `"E10_N50"` or `"E10_N50.rd5"`),
/// returning the canonical base name without `.rd5`.
pub fn validate_tile_name(raw: &str) -> Result<String, DownloadError> {
    parse_canonical_segment_name(raw, false)
        .map(|(canonical, _, _)| canonical)
        .ok_or_else(|| DownloadError::InvalidTileName(raw.to_owned()))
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
        .read_timeout(Duration::from_secs(30))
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
    download_tile_with_options(
        client,
        base_url,
        output_dir,
        tile_raw,
        DownloadOptions {
            force,
            ..DownloadOptions::default()
        },
    )
    .await
}

/// Downloads a single 5°×5° `.rd5` tile using explicit [`DownloadOptions`], retrying transient
/// HTTP (`429`, `500`, `502`, `503`, `504`) and transport errors with bounded exponential backoff
/// and `Retry-After` handling (capped at 15 s).
pub async fn download_tile_with_options(
    client: &Client,
    base_url: &str,
    output_dir: &Path,
    tile_raw: &str,
    options: DownloadOptions,
) -> Result<DownloadOutcome, DownloadError> {
    let tile = validate_tile_name(tile_raw)?;
    tokio::fs::create_dir_all(output_dir).await?;
    let final_path = output_dir.join(format!("{tile}.rd5"));
    let existing_meta = tokio::fs::metadata(&final_path)
        .await
        .ok()
        .filter(|m| m.is_file());
    if !options.force && !options.update && existing_meta.is_some() {
        return Ok(DownloadOutcome::AlreadyExists(final_path));
    }
    let if_modified_since = if !options.force && options.update {
        existing_meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(format_http_date)
    } else {
        None
    };
    let replace_existing = options.force || (options.update && existing_meta.is_some());

    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/{tile}.rd5");
    info!(
        tile = %tile,
        url = %url,
        conditional = if_modified_since.is_some(),
        "downloading .rd5 segment tile"
    );

    let mut attempt = 0usize;
    loop {
        let mut req = client.get(&url);
        if let Some(ref ims) = if_modified_since {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, ims);
        }
        let mut resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                if attempt < options.max_retries && !e.is_builder() && !e.is_redirect() {
                    let delay = retry_delay(attempt, options.retry_base_backoff, None);
                    warn!(
                        tile = %tile,
                        attempt = attempt + 1,
                        max_retries = options.max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %e,
                        "transient download request error; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                return Err(DownloadError::Http {
                    tile,
                    detail: e.to_string(),
                });
            }
        };

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED && if_modified_since.is_some() {
            return Ok(DownloadOutcome::UpToDate(final_path));
        }
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            return Err(DownloadError::NotFound { tile, url });
        }
        if is_retryable_status(status) && attempt < options.max_retries {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let delay = retry_delay(
                attempt,
                options.retry_base_backoff,
                retry_after.as_deref(),
            );
            warn!(
                tile = %tile,
                status = status.as_u16(),
                attempt = attempt + 1,
                max_retries = options.max_retries,
                delay_ms = delay.as_millis() as u64,
                "transient HTTP status downloading tile; retrying"
            );
            tokio::time::sleep(delay).await;
            attempt += 1;
            continue;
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
        let last_modified = resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_http_date);

        let seq = DOWNLOAD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path =
            output_dir.join(format!(".{tile}.rd5.{}.{}.tmp", std::process::id(), seq));
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await?;
        // Arm temp cleanup only after exclusive creation succeeds
        let mut guard = TempFileGuard::new(tmp_path.clone());
        let mut writer = BufWriter::with_capacity(IO_BUF_SIZE, file);

        let mut total_bytes: u64 = 0;
        let mut stream_err: Option<reqwest::Error> = None;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    total_bytes = total_bytes.saturating_add(chunk.len() as u64);
                    if total_bytes > MAX_RD5_BYTES {
                        return Err(DownloadError::TooLarge { tile });
                    }
                    writer.write_all(&chunk).await?;
                }
                Ok(None) => break,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = stream_err {
            drop(writer);
            drop(guard);
            if attempt < options.max_retries {
                let delay = retry_delay(attempt, options.retry_base_backoff, None);
                warn!(
                    tile = %tile,
                    attempt = attempt + 1,
                    max_retries = options.max_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = %e,
                    "transient error streaming tile body; retrying"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }
            return Err(DownloadError::Http {
                tile,
                detail: e.to_string(),
            });
        }
        writer.flush().await?;
        let file = writer.into_inner();
        file.sync_data().await?;
        if let Some(modified) = last_modified {
            let std_file = file.into_std().await;
            if let Err(e) = std_file.set_modified(modified) {
                warn!(tile = %tile, error = %e, "failed preserving upstream Last-Modified mtime");
            }
            drop(std_file);
        } else {
            drop(file);
        }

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

        if replace_existing {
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
        return Ok(DownloadOutcome::Downloaded {
            path: final_path,
            bytes: total_bytes,
        });
    }
}

/// Strictly validates a downloaded `.rd5` container in a single buffered sequential pass:
/// - Opens the file once with a 256 KiB `BufReader` (zero per-block `seek` syscalls).
/// - Requires top-level CRC32 trailer metadata (rejects trailerless legacy containers).
/// - Requires exact file boundary with zero unchecked trailing bytes.
/// - Verifies every 1°×1° sub-file index header CRC and exact sub-file boundaries.
/// - Streams every micro-tile block CRC directly from the `BufReader` internal buffer.
pub fn verify_rd5_file_strict(path: &Path, tile: &str) -> Result<(), DownloadError> {
    let corrupt = |detail: String| DownloadError::Corrupt {
        tile: tile.to_owned(),
        detail,
    };

    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 200 {
        return Err(corrupt(format!(
            "file too short for top index header ({file_len} < 200 bytes)"
        )));
    }

    // 1. Read & validate 200-byte top-level index header directly from the raw file
    // before wrapping the body in a 256 KiB `BufReader` (avoids reading and discarding
    // a full buffer just to seek back to offset 200).
    let mut header = [0u8; 200];
    file.read_exact(&mut header)
        .map_err(|e| corrupt(e.to_string()))?;
    let file_index_crc = crc32(&header);

    let mut file_index = [0u64; 25];
    let mut prev_offset = 200u64;
    for (i, (slot, chunk)) in file_index
        .iter_mut()
        .zip(header.as_chunks::<8>().0)
        .enumerate()
    {
        let lv = u64::from_be_bytes(*chunk);
        let offset = lv & 0x0000_ffff_ffff_ffff;
        if offset < prev_offset || offset > file_len {
            return Err(corrupt(format!(
                "non-monotonic or out-of-bounds top index at {i}: {offset} (prev={prev_offset}, len={file_len})"
            )));
        }
        prev_offset = offset;
        *slot = offset;
    }

    // 2. Require and validate exact CRC32 trailer metadata (112 bytes base or 113 bytes with elevation_type)
    let pos = file_index[24];
    let trailer_bytes = file_len.saturating_sub(pos);
    if trailer_bytes == 0 {
        return Err(corrupt(
            "missing required CRC32 trailer metadata".to_owned(),
        ));
    }
    if trailer_bytes != 112 && trailer_bytes != 113 {
        return Err(corrupt(format!(
            "unexpected trailing bytes: got {trailer_bytes}, expected 112 or 113"
        )));
    }

    file.seek(SeekFrom::Start(pos))?;
    let mut trailer = [0u8; 113];
    let trailer_slice = &mut trailer[..trailer_bytes as usize];
    file.read_exact(trailer_slice)
        .map_err(|e| corrupt(e.to_string()))?;

    let crc_data = i32::from_be_bytes([
        trailer_slice[8],
        trailer_slice[9],
        trailer_slice[10],
        trailer_slice[11],
    ]);
    let divisor: usize = if crc_data == file_index_crc {
        80
    } else if (crc_data ^ 2) == file_index_crc {
        32
    } else {
        return Err(corrupt("top index checksum error".to_owned()));
    };

    let mut header_crcs = [0i32; 25];
    for (slot, chunk) in header_crcs
        .iter_mut()
        .zip(trailer_slice[12..112].as_chunks::<4>().0)
    {
        *slot = i32::from_be_bytes(*chunk);
    }

    // 3. Single sequential buffered pass over all 25 sub-files starting at offset 200
    file.seek(SeekFrom::Start(200))?;
    let mut reader = BufReader::with_capacity(IO_BUF_SIZE, file);
    let ncaches = divisor * divisor;
    let index_size = ncaches * 4;
    let mut sub_index_buf = vec![0u8; index_size];
    let mut pos_idx = vec![0u32; ncaches];
    let mut crc_tail = [0u8; 4];

    for sub_idx in 0..25usize {
        let sub_start = if sub_idx == 0 {
            200
        } else {
            file_index[sub_idx - 1]
        };
        let sub_end = file_index[sub_idx];
        if sub_end == sub_start {
            continue;
        }
        let sub_len = sub_end
            .checked_sub(sub_start)
            .ok_or_else(|| corrupt(format!("sub-file {sub_idx} start_pos past end")))?;
        if sub_len < index_size as u64 {
            return Err(corrupt(format!(
                "tile {sub_idx} shorter than subindex ({sub_len} < {index_size})"
            )));
        }

        reader
            .read_exact(&mut sub_index_buf)
            .map_err(|e| corrupt(e.to_string()))?;
        if crc32(&sub_index_buf) != header_crcs[sub_idx] {
            return Err(corrupt(format!(
                "sub index checksum error at tile {sub_idx}"
            )));
        }

        let mut prev_pos = index_size as u32;
        for (i, (slot, chunk)) in pos_idx
            .iter_mut()
            .zip(sub_index_buf.as_chunks::<4>().0)
            .enumerate()
        {
            let p = u32::from_be_bytes(*chunk);
            if p < prev_pos || u64::from(p) > sub_len {
                return Err(corrupt(format!(
                    "non-monotonic or out-of-bounds tile offset in sub-file {sub_idx}:{i}"
                )));
            }
            prev_pos = p;
            *slot = p;
        }

        let last_rel = u64::from(*pos_idx.last().unwrap_or(&0));
        if last_rel != sub_len {
            return Err(corrupt(format!(
                "sub-file {sub_idx} has unchecked trailing bytes ({last_rel} != {sub_len})"
            )));
        }

        let mut prev_rel = index_size as u64;
        for (tile_i, &rel_end_u32) in pos_idx.iter().enumerate() {
            let rel_end = u64::from(rel_end_u32);
            let block_len = rel_end - prev_rel;
            prev_rel = rel_end;

            if block_len == 0 {
                continue;
            }
            if block_len < 4 {
                return Err(corrupt(format!(
                    "sub-tile {sub_idx}:{tile_i} too short ({block_len} bytes)"
                )));
            }

            // Stream CRC32 directly over BufReader's internal 256 KiB buffer (zero extra copy)
            let mut remaining = block_len - 4;
            let mut crc = 0xffff_ffffu32;
            while remaining > 0 {
                let avail = reader.fill_buf()?;
                if avail.is_empty() {
                    return Err(corrupt(format!(
                        "unexpected EOF in sub-file {sub_idx} tile {tile_i}"
                    )));
                }
                let take = (remaining as usize).min(avail.len());
                crc = crc32_update(crc, &avail[..take]);
                reader.consume(take);
                remaining -= take as u64;
            }
            reader
                .read_exact(&mut crc_tail)
                .map_err(|e| corrupt(e.to_string()))?;
            let stored_crc = i32::from_be_bytes(crc_tail);
            if ((crc as i32) ^ 2) != stored_crc {
                return Err(corrupt(format!(
                    "CRC mismatch in sub-file {sub_idx} tile {tile_i}"
                )));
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
    waiter_slots: Arc<Semaphore>,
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
            waiter_slots: Arc::new(Semaphore::new(MAX_AUTO_DOWNLOAD_WAITERS)),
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
        let inner_for_invalidate = Arc::clone(&self.inner);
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
                Ok(_permit) => {
                    let opts = DownloadOptions {
                        max_retries: 0,
                        ..DownloadOptions::default()
                    };
                    match tokio::time::timeout(
                        AUTO_DOWNLOAD_TOTAL_TIMEOUT,
                        download_tile_with_options(&client, &base_url, &dir, &tile_owned, opts),
                    )
                    .await
                    {
                        Ok(Ok(DownloadOutcome::Downloaded { .. })) => {
                            inner_for_invalidate.invalidate_segments_list();
                            Ok(())
                        }
                        Ok(Ok(DownloadOutcome::AlreadyExists(_)) | Ok(DownloadOutcome::UpToDate(_))) => {
                            inner_for_invalidate.invalidate_segments_list();
                            Ok(())
                        }
                        Ok(Err(e)) => {
                            let ttl = match e {
                                DownloadError::NotFound { .. } => NEGATIVE_CACHE_NOT_FOUND_TTL,
                                _ => NEGATIVE_CACHE_TRANSIENT_TTL,
                            };
                            Err((e.to_string(), ttl))
                        }
                        Err(_) => Err((
                            format!(
                                "on-demand download timed out after {}s",
                                AUTO_DOWNLOAD_TOTAL_TIMEOUT.as_secs()
                            ),
                            NEGATIVE_CACHE_TRANSIENT_TTL,
                        )),
                    }
                }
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
        if current_request_aborted() {
            signal_request_cancelled();
            return;
        }
        let Ok(tile) = validate_tile_name(base_name) else {
            return;
        };
        if self.is_negatively_cached(&tile) {
            return;
        }
        let Ok(_waiter_slot) = self.waiter_slots.try_acquire() else {
            warn!(tile = %tile, limit = MAX_AUTO_DOWNLOAD_WAITERS, "on-demand .rd5 waiter limit reached");
            return;
        };
        let now = Instant::now();
        let max_wait = now + AUTO_DOWNLOAD_WAIT_TIMEOUT;
        let deadline = match current_request_deadline() {
            Some(req_deadline) => max_wait.min(req_deadline),
            None => max_wait,
        };
        if deadline <= now {
            if current_request_expired() {
                signal_request_cancelled();
            }
            return;
        }
        let Some(comp) = self.get_or_spawn_download(&tile) else {
            return;
        };

        // Release any routing concurrency permit while parked on network I/O wait, then
        // re-acquire it before resuming CPU-bound routing.
        let _ = with_yielded_permit(|| {
            let (mtx, cvar) = &*comp;
            let mut guard = mtx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while guard.is_none() {
                if current_request_cancelled() {
                    break;
                }
                if current_request_expired() {
                    signal_request_cancelled();
                    break;
                }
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
        });
        if current_request_expired() {
            signal_request_cancelled();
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
        if current_request_aborted() {
            signal_request_cancelled();
            return Ok(None);
        }
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        self.inner.list_segments_cached()
    }

    fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
        self.inner.try_list_segments_cached()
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
        if current_request_aborted() {
            signal_request_cancelled();
            return Ok(None);
        }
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
        if current_request_aborted() {
            signal_request_cancelled();
            return Ok(None);
        }
        self.inner
            .open_osm_file(lon_degree, lat_degree, expected_lookup_version)
    }

    fn read_tile(
        &self,
        osmf: &Arc<OsmFile>,
        sub_idx: usize,
    ) -> brouter_mapaccess::Result<Option<Arc<DecodedTile>>> {
        self.inner.read_tile(osmf, sub_idx)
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
        assert_eq!(
            tiles_for_bbox(5.0, 50.0, 10.0, 55.0).unwrap(),
            vec!["E5_N50"]
        );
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

    #[test]
    fn verify_rd5_file_strict_validates_and_rejects_corruption() {
        use brouter_mapaccess::rd5_diff::write_rd5_container;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_verify_strict_{nonce}"));
        std::fs::create_dir_all(&tmp).unwrap();

        let tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|t| {
            if t % 5 == 0 {
                let mut sub = vec![None; 1024];
                sub[0] = Some(vec![0x11, 0x22, 0x33, 0x44, t as u8]);
                sub[512] = Some(vec![0xAB; 4096]);
                Some(sub)
            } else {
                None
            }
        });
        let valid = write_rd5_container(10, 1_700_000_000, 3, &tiles);
        let path = tmp.join("E5_N50.rd5");
        std::fs::write(&path, &valid).unwrap();
        verify_rd5_file_strict(&path, "E5_N50").expect("valid container must pass");

        // 1. Corrupt top index header
        let mut bad_top = valid.clone();
        bad_top[0] ^= 0x01;
        std::fs::write(&path, &bad_top).unwrap();
        assert!(verify_rd5_file_strict(&path, "E5_N50").is_err());

        // 2. Corrupt sub-index byte
        let mut bad_sub = valid.clone();
        bad_sub[204] ^= 0xFF;
        std::fs::write(&path, &bad_sub).unwrap();
        assert!(verify_rd5_file_strict(&path, "E5_N50").is_err());

        // 3. Corrupt micro-tile payload byte
        let mut bad_payload = valid.clone();
        bad_payload[200 + 4096 + 1] ^= 0xFF;
        std::fs::write(&path, &bad_payload).unwrap();
        assert!(verify_rd5_file_strict(&path, "E5_N50").is_err());

        // 4. Reject unchecked trailing garbage byte
        let mut trailing = valid.clone();
        trailing.push(0x00);
        std::fs::write(&path, &trailing).unwrap();
        assert!(verify_rd5_file_strict(&path, "E5_N50").is_err());

        // 5. Reject trailerless legacy container
        let trailerless = &valid[..valid.len() - 113];
        std::fs::write(&path, trailerless).unwrap();
        assert!(verify_rd5_file_strict(&path, "E5_N50").is_err());

        // 6. Accept legacy divisor=80 container with 112-byte trailer (no elevation byte)
        let mut header = [0u8; 200];
        for chunk in header.as_chunks_mut::<8>().0 {
            *chunk = 200u64.to_be_bytes();
        }
        let top_crc = brouter_util::crc32(&header);
        let mut div80 = Vec::with_capacity(200 + 112);
        div80.extend_from_slice(&header);
        div80.extend_from_slice(&1_700_000_000i64.to_be_bytes());
        div80.extend_from_slice(&top_crc.to_be_bytes());
        div80.extend_from_slice(&[0u8; 100]);
        assert_eq!(div80.len(), 312);
        std::fs::write(&path, &div80).unwrap();
        verify_rd5_file_strict(&path, "E5_N50").expect("divisor=80 112-byte trailer must pass");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn ensure_tile_cancellation_unblocks_waiter_promptly() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        use axum::Router;
        use axum::routing::get;
        use brouter_mapaccess::FileSegmentSource;
        use brouter_mapaccess::io_context::{BlockingWaitYielder, enter_request_io_context};

        struct CountingYielder {
            released: Arc<AtomicUsize>,
            reacquired: Arc<AtomicUsize>,
        }
        impl BlockingWaitYielder for CountingYielder {
            fn release(&mut self) {
                self.released.fetch_add(1, Ordering::SeqCst);
            }
            fn reacquire(&mut self, _cancel: &AtomicBool, _deadline: Option<Instant>) -> bool {
                self.reacquired.fetch_add(1, Ordering::SeqCst);
                false
            }
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_cancel_wait_{nonce}"));
        std::fs::create_dir_all(&tmp).unwrap();

        let mirror_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&mirror_hits);
        let mirror = Router::new().route(
            "/{tile}",
            get(move || {
                let hits = Arc::clone(&hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    axum::http::StatusCode::NOT_FOUND
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mirror_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mirror).await;
        });

        let source = Arc::new(
            DownloadOnDemandSegmentSource::new(
                Arc::new(FileSegmentSource::new(&tmp)),
                format!("http://{addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicUsize::new(0));
        let reacquired = Arc::new(AtomicUsize::new(0));
        let worker_cancel = Arc::clone(&cancel);
        let worker_source = Arc::clone(&source);
        let worker_released = Arc::clone(&released);
        let worker_reacquired = Arc::clone(&reacquired);
        let handle = tokio::task::spawn_blocking(move || {
            let yielder = CountingYielder {
                released: worker_released,
                reacquired: worker_reacquired,
            };
            let _guard = enter_request_io_context(
                worker_cancel,
                Some(Instant::now() + Duration::from_secs(10)),
                Some(Box::new(yielder)),
            );
            worker_source.ensure_tile("E10_N50");
        });

        let wait_start = Instant::now();
        while mirror_hits.load(Ordering::SeqCst) == 0
            && wait_start.elapsed() < Duration::from_secs(3)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            mirror_hits.load(Ordering::SeqCst) >= 1,
            "mirror must be hit"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            released.load(Ordering::SeqCst),
            1,
            "waiting worker must yield its permit"
        );

        cancel.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_millis(750), handle)
            .await
            .expect("cancelled ensure_tile must return promptly")
            .expect("blocking worker must not panic");
        assert_eq!(
            reacquired.load(Ordering::SeqCst),
            0,
            "cancelled waiter must not reacquire a permit"
        );
        assert_eq!(
            source.waiter_slots.available_permits(),
            MAX_AUTO_DOWNLOAD_WAITERS,
            "waiter slot must be released when cancellation breaks the wait"
        );

        mirror_handle.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_http_date_matches_rfc9110_examples() {
        use std::time::{Duration, UNIX_EPOCH};

        assert_eq!(
            format_http_date(UNIX_EPOCH).as_deref(),
            Some("Thu, 01 Jan 1970 00:00:00 GMT")
        );
        assert_eq!(
            format_http_date(UNIX_EPOCH + Duration::from_secs(784_111_777)).as_deref(),
            Some("Sun, 06 Nov 1994 08:49:37 GMT")
        );
        assert_eq!(
            format_http_date(UNIX_EPOCH + Duration::from_secs(951_782_400)).as_deref(),
            Some("Tue, 29 Feb 2000 00:00:00 GMT")
        );
        assert_eq!(
            format_http_date(UNIX_EPOCH + Duration::from_secs(1_709_164_800)).as_deref(),
            Some("Thu, 29 Feb 2024 00:00:00 GMT")
        );

        // Round-trip parse_http_date
        assert_eq!(
            parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(UNIX_EPOCH)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(UNIX_EPOCH + Duration::from_secs(784_111_777))
        );
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2000 00:00:00 GMT"),
            Some(UNIX_EPOCH + Duration::from_secs(951_782_400))
        );
        assert_eq!(
            parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT"),
            Some(UNIX_EPOCH + Duration::from_secs(1_709_164_800))
        );
        assert_eq!(parse_http_date("Fri, 29 Feb 2021 00:00:00 GMT"), None);
        assert_eq!(parse_http_date("not a date"), None);
    }

    #[test]
    fn parse_retry_after_caps_at_max() {
        assert_eq!(parse_retry_after("0"), Some(Duration::from_secs(0)));
        assert_eq!(parse_retry_after(" 2 "), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after("120"), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after("abc"), None);
        assert_eq!(parse_retry_after("-1"), None);
    }

    #[tokio::test]
    async fn download_retries_transient_503_and_skips_non_retryable() {
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use brouter_mapaccess::rd5_diff::write_rd5_container;
        use std::sync::atomic::AtomicUsize;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_dl_retry_{nonce}"));
        std::fs::create_dir_all(&tmp).unwrap();

        let empty_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let rd5_bytes = Arc::new(write_rd5_container(10, 1_700_000_000, 3, &empty_tiles));
        let hits_503 = Arc::new(AtomicUsize::new(0));
        let hits_404 = Arc::new(AtomicUsize::new(0));
        let hits_403 = Arc::new(AtomicUsize::new(0));

        let app = Router::new().route(
            "/{tile}",
            get({
                let rd5_bytes = Arc::clone(&rd5_bytes);
                let hits_503 = Arc::clone(&hits_503);
                let hits_404 = Arc::clone(&hits_404);
                let hits_403 = Arc::clone(&hits_403);
                move |axum::extract::Path(tile): axum::extract::Path<String>| {
                    let rd5_bytes = Arc::clone(&rd5_bytes);
                    let hits_503 = Arc::clone(&hits_503);
                    let hits_404 = Arc::clone(&hits_404);
                    let hits_403 = Arc::clone(&hits_403);
                    async move {
                        match tile.as_str() {
                            "E5_N50.rd5" => {
                                let n = hits_503.fetch_add(1, Ordering::SeqCst);
                                if n < 2 {
                                    let mut headers = HeaderMap::new();
                                    headers.insert(
                                        axum::http::header::RETRY_AFTER,
                                        "0".parse().unwrap(),
                                    );
                                    (StatusCode::SERVICE_UNAVAILABLE, headers, Vec::<u8>::new())
                                        .into_response()
                                } else {
                                    (StatusCode::OK, (*rd5_bytes).clone()).into_response()
                                }
                            }
                            "E10_N50.rd5" => {
                                hits_404.fetch_add(1, Ordering::SeqCst);
                                StatusCode::NOT_FOUND.into_response()
                            }
                            _ => {
                                hits_403.fetch_add(1, Ordering::SeqCst);
                                StatusCode::FORBIDDEN.into_response()
                            }
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = build_download_client().unwrap();
        let opts = DownloadOptions {
            force: false,
            update: false,
            max_retries: MAX_DOWNLOAD_RETRIES,
            retry_base_backoff: Duration::from_millis(10),
        };
        let out = download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E5_N50", opts)
            .await
            .expect("transient 503 should succeed on retry");
        assert!(matches!(out, DownloadOutcome::Downloaded { .. }));
        assert_eq!(hits_503.load(Ordering::SeqCst), 3);

        let err_404 =
            download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E10_N50", opts)
                .await
                .unwrap_err();
        assert!(matches!(err_404, DownloadError::NotFound { .. }));
        assert_eq!(hits_404.load(Ordering::SeqCst), 1, "404 must not be retried");

        let err_403 =
            download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E15_N50", opts)
                .await
                .unwrap_err();
        assert!(matches!(err_403, DownloadError::Http { .. }));
        assert_eq!(hits_403.load(Ordering::SeqCst), 1, "403 must not be retried");

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn download_update_sends_if_modified_since_and_handles_304_and_200() {
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use brouter_mapaccess::rd5_diff::write_rd5_container;
        use std::sync::atomic::AtomicUsize;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("brouter_dl_update_{nonce}"));
        std::fs::create_dir_all(&tmp).unwrap();

        let empty_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let old_bytes = Arc::new(write_rd5_container(10, 1_700_000_000, 3, &empty_tiles));
        let new_bytes = Arc::new(write_rd5_container(10, 1_710_000_000, 3, &empty_tiles));
        assert_ne!(*old_bytes, *new_bytes);
        let target = tmp.join("E5_N50.rd5");

        const LM_OLD: &str = "Thu, 21 Oct 2021 07:28:00 GMT";
        const LM_NEW: &str = "Fri, 22 Oct 2021 08:00:00 GMT";

        let saw_ims = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let stage = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/E5_N50.rd5",
            get({
                let saw_ims = Arc::clone(&saw_ims);
                let stage = Arc::clone(&stage);
                let old_bytes = Arc::clone(&old_bytes);
                let new_bytes = Arc::clone(&new_bytes);
                move |headers: HeaderMap| {
                    let saw_ims = Arc::clone(&saw_ims);
                    let stage = Arc::clone(&stage);
                    let old_bytes = Arc::clone(&old_bytes);
                    let new_bytes = Arc::clone(&new_bytes);
                    async move {
                        let ims = headers
                            .get(axum::http::header::IF_MODIFIED_SINCE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        saw_ims.lock().unwrap().push(ims);
                        match stage.load(Ordering::SeqCst) {
                            0 => {
                                let mut h = HeaderMap::new();
                                h.insert(axum::http::header::LAST_MODIFIED, LM_OLD.parse().unwrap());
                                (StatusCode::OK, h, (*old_bytes).clone()).into_response()
                            }
                            1 => StatusCode::NOT_MODIFIED.into_response(),
                            _ => {
                                let mut h = HeaderMap::new();
                                h.insert(axum::http::header::LAST_MODIFIED, LM_NEW.parse().unwrap());
                                (StatusCode::OK, h, (*new_bytes).clone()).into_response()
                            }
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = build_download_client().unwrap();
        let opts = DownloadOptions {
            force: false,
            update: true,
            max_retries: MAX_DOWNLOAD_RETRIES,
            retry_base_backoff: Duration::from_millis(10),
        };

        // 1. Initial download stores upstream Last-Modified (from 2021) as file mtime.
        let out_initial =
            download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E5_N50", opts)
                .await
                .expect("initial download should succeed");
        assert!(matches!(out_initial, DownloadOutcome::Downloaded { .. }));
        let mtime1 = std::fs::metadata(&target).unwrap().modified().unwrap();
        assert_eq!(format_http_date(mtime1).as_deref(), Some(LM_OLD));

        // 2. Follow-up --update sends that exact 2021 Last-Modified in If-Modified-Since.
        stage.store(1, Ordering::SeqCst);
        let out_304 =
            download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E5_N50", opts)
                .await
                .expect("304 should succeed");
        assert_eq!(out_304, DownloadOutcome::UpToDate(target.clone()));
        assert_eq!(std::fs::read(&target).unwrap(), *old_bytes, "304 must preserve existing file");

        // 3. Upstream update replaces file atomically and updates mtime to new Last-Modified.
        stage.store(2, Ordering::SeqCst);
        let out_200 =
            download_tile_with_options(&client, &format!("http://{addr}"), &tmp, "E5_N50", opts)
                .await
                .expect("200 update should succeed");
        assert!(matches!(out_200, DownloadOutcome::Downloaded { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), *new_bytes, "200 must replace file atomically");
        let mtime2 = std::fs::metadata(&target).unwrap().modified().unwrap();
        assert_eq!(format_http_date(mtime2).as_deref(), Some(LM_NEW));

        let recorded = saw_ims.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![None, Some(LM_OLD.to_owned()), Some(LM_OLD.to_owned())]
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

//! Native filesystem / GCS-FUSE backed [`PoiSource`] with periodic immutable release pointer
//! refresh, byte-budgeted decoded `.bpoi` LRU cache, negative read caching, and dataset integrity
//! verification (`brouter pois check`).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use brouter_pois::{
    CLASSIFICATION_SCHEMA_VERSION, CurrentReleasePointer, PoiCategory, PoiError, PoiManifest,
    PoiManifestSnapshot, PoiSource, PoiStatusResponse, Result, TileCoord, TileState,
    decode_bpoi_tile, schema_fingerprint_hex, verify_bpoi_container,
};
use tracing::{info, warn};

const POINTER_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(15);
const NEGATIVE_CACHE_MAX_ENTRIES: usize = 512;

#[derive(Debug)]
struct CachedTileEntry {
    key: (String, TileCoord),
    tile: Arc<brouter_pois::BpoiTile>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct TileLruCache {
    max_bytes: usize,
    used_bytes: usize,
    entries: VecDeque<CachedTileEntry>,
}

impl TileLruCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            entries: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &(String, TileCoord)) -> Option<Arc<brouter_pois::BpoiTile>> {
        let pos = self.entries.iter().position(|e| &e.key == key)?;
        let entry = self.entries.remove(pos)?;
        let tile = Arc::clone(&entry.tile);
        self.entries.push_back(entry);
        Some(tile)
    }

    fn insert(&mut self, key: (String, TileCoord), tile: Arc<brouter_pois::BpoiTile>) {
        if self.max_bytes == 0 {
            return;
        }
        let bytes = tile.heap_bytes();
        if bytes > self.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        while self.used_bytes + bytes > self.max_bytes {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.used_bytes = self.used_bytes.saturating_sub(evicted.bytes);
        }
        self.used_bytes += bytes;
        self.entries.push_back(CachedTileEntry { key, tile, bytes });
    }
}

#[derive(Debug)]
struct ActiveRelease {
    snapshot: Option<Arc<PoiManifestSnapshot>>,
    last_checked: Instant,
}

/// Filesystem / GCS-FUSE backed `.bpoi` v1 store implementing [`PoiSource`].
#[derive(Debug)]
pub struct FilePoiStore {
    root_dir: PathBuf,
    active: RwLock<ActiveRelease>,
    cache: Mutex<TileLruCache>,
    negative_cache: Mutex<HashMap<(String, TileCoord), Instant>>,
}

/// Enforce the container limit while reading, even if a mounted object changes size.
pub(super) fn read_tile_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let limit = brouter_pois::BPOI_HEADER_LEN + brouter_pois::MAX_STORED_TILE_BYTES;
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "oversized POI tile"));
    }
    Ok(bytes)
}

impl FilePoiStore {
    /// Opens a POI dataset directory (`<root_dir>/v1/current.json` -> immutable release).
    /// Succeeds even if the directory is currently empty (serving `available: false` until a
    /// release is published into it).
    pub fn open(root_dir: impl Into<PathBuf>, cache_budget_bytes: usize) -> Self {
        let root_dir = root_dir.into();
        let initial = match load_active_snapshot(&root_dir) {
            Ok(Some(snap)) => {
                info!(
                    root = %root_dir.display(),
                    release = %snap.manifest.release,
                    present_tiles = snap.present_tile_count,
                    empty_tiles = snap.empty_tile_count,
                    records = snap.total_records,
                    "loaded local POI index release"
                );
                Some(Arc::new(snap))
            }
            Ok(None) => {
                info!(
                    root = %root_dir.display(),
                    "POI directory initialized with no active release yet (hybrid live fallback active)"
                );
                None
            }
            Err(e) => {
                warn!(
                    root = %root_dir.display(),
                    error = %e,
                    "failed loading initial POI release (hybrid live fallback active)"
                );
                None
            }
        };

        Self {
            root_dir,
            active: RwLock::new(ActiveRelease {
                snapshot: initial,
                last_checked: Instant::now(),
            }),
            cache: Mutex::new(TileLruCache::new(cache_budget_bytes)),
            negative_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Forces an immediate check of `v1/current.json` and atomically swaps the active release if a
    /// newer valid release is present. Continues serving the previous valid snapshot on errors.
    pub fn refresh_if_stale(&self, force: bool) -> Option<Arc<PoiManifestSnapshot>> {
        {
            let guard = self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !force && guard.last_checked.elapsed() < POINTER_REFRESH_INTERVAL {
                return guard.snapshot.clone();
            }
        }

        let mut guard = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !force && guard.last_checked.elapsed() < POINTER_REFRESH_INTERVAL {
            return guard.snapshot.clone();
        }
        guard.last_checked = Instant::now();

        match load_active_snapshot(&self.root_dir) {
            Ok(Some(new_snap)) => {
                let changed = guard.snapshot.as_ref().is_none_or(|cur| {
                    cur.manifest.release != new_snap.manifest.release
                        || cur.manifest.built_at != new_snap.manifest.built_at
                        || cur.manifest.tiles != new_snap.manifest.tiles
                });
                if changed {
                    info!(
                        release = %new_snap.manifest.release,
                        present_tiles = new_snap.present_tile_count,
                        records = new_snap.total_records,
                        "activated updated local POI release"
                    );
                    guard.snapshot = Some(Arc::new(new_snap));
                    // Clear decoded tile cache if manifest changed under same/new release
                    if let Ok(mut cache) = self.cache.lock() {
                        cache.entries.clear();
                        cache.used_bytes = 0;
                    }
                }
            }
            Ok(None) => {
                // Keep existing snapshot if pointer briefly vanished during non-atomic copy,
                // unless we never had one.
            }
            Err(e) => {
                warn!(
                    root = %self.root_dir.display(),
                    error = %e,
                    "keeping previous POI snapshot after failed release refresh"
                );
            }
        }
        guard.snapshot.clone()
    }

    pub fn status(&self) -> PoiStatusResponse {
        match self.refresh_if_stale(false) {
            Some(snap) => PoiStatusResponse {
                enabled: true,
                available: true,
                release: Some(snap.manifest.release.clone()),
                schema: snap.manifest.schema_version,
                schema_fingerprint: snap.manifest.schema_fingerprint.clone(),
                built_at: Some(snap.manifest.built_at),
                source_timestamp: snap.manifest.source_timestamp,
                tile_count: snap.tiles.len(),
                present_tile_count: snap.present_tile_count,
                empty_tile_count: snap.empty_tile_count,
                total_records: snap.total_records,
                categories: snap.manifest.categories.clone(),
            },
            None => PoiStatusResponse {
                enabled: true,
                available: false,
                release: None,
                schema: CLASSIFICATION_SCHEMA_VERSION,
                schema_fingerprint: schema_fingerprint_hex(),
                built_at: None,
                source_timestamp: None,
                tile_count: 0,
                present_tile_count: 0,
                empty_tile_count: 0,
                total_records: 0,
                categories: PoiCategory::ALL.to_vec(),
            },
        }
    }

    fn is_negatively_cached(&self, key: &(String, TileCoord)) -> bool {
        let mut guard = self
            .negative_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&exp) = guard.get(key) {
            if Instant::now() < exp {
                return true;
            }
            guard.remove(key);
        }
        false
    }

    fn mark_negative(&self, key: (String, TileCoord)) {
        let mut guard = self
            .negative_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if guard.len() >= NEGATIVE_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
            guard.retain(|_, exp| now < *exp);
            if guard.len() >= NEGATIVE_CACHE_MAX_ENTRIES
                && let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, exp)| **exp)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, now + NEGATIVE_CACHE_TTL);
    }
}

impl PoiSource for FilePoiStore {
    fn current_snapshot(&self) -> Option<Arc<PoiManifestSnapshot>> {
        self.refresh_if_stale(false)
    }

    fn load_tile(&self, release: &str, tile: TileCoord) -> Result<Option<Arc<brouter_pois::BpoiTile>>> {
        if release.contains('/') || release.contains('\\') || release.contains("..") {
            return Err(PoiError::InvalidManifest(format!(
                "invalid release identifier `{release}`"
            )));
        }
        let key = (release.to_owned(), tile);
        {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = cache.get(&key) {
                return Ok(Some(hit));
            }
        }
        if self.is_negatively_cached(&key) {
            return Ok(None);
        }

        let path = self
            .root_dir
            .join("v1")
            .join("releases")
            .join(release)
            .join("tiles")
            .join(format!("{}.bpoi", tile.name()));

        let raw = match read_tile_bytes(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.mark_negative(key);
                return Ok(None);
            }
            Err(e) => {
                self.mark_negative(key);
                return Err(PoiError::Storage(format!(
                    "failed reading {}: {e}",
                    path.display()
                )));
            }
        };

        let decoded = match decode_bpoi_tile(&raw, false) {
            Ok(t) => Arc::new(t),
            Err(e) => {
                warn!(
                    path = %path.display(),
                    error = %e,
                    "corrupt or incompatible .bpoi tile (downgrading coverage)"
                );
                self.mark_negative(key);
                return Err(e);
            }
        };

        if decoded.tile != tile {
            self.mark_negative(key);
            return Err(PoiError::InvalidTile(format!(
                "tile {} contained header for {}",
                tile, decoded.tile
            )));
        }

        // Cross-check decoded tile header against the active snapshot's manifest entry so a stale
        // or mismatched tile file is never cached or returned as authoritative.
        if let Some(snap) = self.current_snapshot()
            && snap.manifest.release == release
            && let Some((entry, _)) = snap.tiles.get(&tile)
        {
            let expected_crc = entry.parsed_crc32()?;
            if decoded.header.crc32 != expected_crc || decoded.header.record_count != entry.records {
                self.mark_negative(key);
                return Err(PoiError::InvalidTile(format!(
                    "tile {} does not match manifest CRC/record count",
                    tile
                )));
            }
        }

        {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.insert(key, Arc::clone(&decoded));
        }

        Ok(Some(decoded))
    }
}

/// Loads and validates `<root>/v1/current.json` and its referenced `manifest.json`.
pub fn load_active_snapshot(root_dir: &Path) -> Result<Option<PoiManifestSnapshot>> {
    let ptr_path = root_dir.join("v1").join("current.json");
    let ptr_raw = match fs::read(&ptr_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PoiError::Storage(format!(
                "failed reading {}: {e}",
                ptr_path.display()
            )));
        }
    };
    let ptr: CurrentReleasePointer = serde_json::from_slice(&ptr_raw)
        .map_err(|e| PoiError::InvalidManifest(format!("invalid current.json: {e}")))?;
    if ptr.release.contains('/') || ptr.release.contains('\\') || ptr.release.contains("..") {
        return Err(PoiError::InvalidManifest(format!(
            "unsafe release id `{}` in current.json",
            ptr.release
        )));
    }
    let manifest_path = root_dir
        .join("v1")
        .join("releases")
        .join(&ptr.release)
        .join("manifest.json");
    let manifest_raw = fs::read(&manifest_path).map_err(|e| {
        PoiError::Storage(format!("failed reading {}: {e}", manifest_path.display()))
    })?;
    let manifest: PoiManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| PoiError::InvalidManifest(format!("invalid manifest.json: {e}")))?;
    if manifest.release != ptr.release {
        return Err(PoiError::InvalidManifest(format!(
            "current.json points to `{}` but manifest declares `{}`",
            ptr.release, manifest.release
        )));
    }
    Ok(Some(PoiManifestSnapshot::from_manifest(manifest)?))
}

/// Summary returned by [`check_poi_dataset`].
#[derive(Debug, Clone)]
pub struct PoiCheckSummary {
    pub release: String,
    pub present_checked: usize,
    pub empty_entries: usize,
    pub total_records: u64,
    pub deep: bool,
}

/// Verifies a `.bpoi` dataset directory (`v1/current.json`, `manifest.json`, and every `Present`
/// tile's CRC32, byte length, record count, and—when `deep == true`—full record/spatial order).
pub fn check_poi_dataset(root_dir: &Path, deep: bool) -> Result<PoiCheckSummary> {
    let snap = load_active_snapshot(root_dir)?.ok_or_else(|| {
        PoiError::InvalidManifest(format!(
            "no active v1/current.json release found in {}",
            root_dir.display()
        ))
    })?;
    let tiles_dir = root_dir
        .join("v1")
        .join("releases")
        .join(&snap.manifest.release)
        .join("tiles");

    let mut present_checked = 0usize;
    let mut empty_entries = 0usize;
    let mut total_records = 0u64;

    for (coord, (entry, manifest_mask)) in &snap.tiles {
        match entry.state {
            TileState::Empty => {
                empty_entries += 1;
            }
            TileState::Present => {
                let path = tiles_dir.join(format!("{}.bpoi", coord.name()));
                let raw = read_tile_bytes(&path).map_err(|e| {
                    PoiError::Storage(format!("missing present tile {}: {e}", path.display()))
                })?;
                if raw.len() != entry.bytes as usize {
                    return Err(PoiError::InvalidTile(format!(
                        "tile {} byte length mismatch: manifest={}, disk={}",
                        coord,
                        entry.bytes,
                        raw.len()
                    )));
                }
                let expected_crc = entry.parsed_crc32()?;
                let header = if deep {
                    let decoded = decode_bpoi_tile(&raw, true)?;
                    if decoded.coverage != *manifest_mask {
                        return Err(PoiError::InvalidTile(format!(
                            "tile {} embedded coverage mask does not match manifest",
                            coord
                        )));
                    }
                    decoded.header
                } else {
                    verify_bpoi_container(&raw)?
                };
                if header.tile_coord()? != *coord {
                    return Err(PoiError::InvalidTile(format!(
                        "tile {coord} coordinates do not match manifest"
                    )));
                }
                if header.crc32 != expected_crc {
                    return Err(PoiError::InvalidTile(format!(
                        "tile {} CRC mismatch against manifest: manifest={expected_crc:08x}, tile={:08x}",
                        coord, header.crc32
                    )));
                }
                if header.record_count != entry.records {
                    return Err(PoiError::InvalidTile(format!(
                        "tile {} record count mismatch: manifest={}, tile={}",
                        coord, entry.records, header.record_count
                    )));
                }
                present_checked += 1;
                total_records = total_records.saturating_add(u64::from(header.record_count));
            }
        }
    }

    Ok(PoiCheckSummary {
        release: snap.manifest.release.clone(),
        present_checked,
        empty_entries,
        total_records,
        deep,
    })
}

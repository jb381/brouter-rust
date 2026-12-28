//! Abstract `.rd5` segment storage (`SegmentSource` & `SegmentReader`) with
//! native filesystem and WASM-compatible in-memory implementations.

use std::collections::HashMap;
use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::error::{MapAccessError, Result};
use crate::osm_file::OsmFile;
use crate::physical_file::PhysicalFile;

/// Geographic bounds of an installed 5°×5° `.rd5` segment file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SegmentBounds {
    pub name: String,
    pub lon_min: i32,
    pub lat_min: i32,
    pub lon_max: i32,
    pub lat_max: i32,
    pub size_bytes: u64,
}

/// Computes the canonical base filename (e.g. `"E5_N50"`, `"W10_S5"`) for an
/// offset integer degree `(lon_degree, lat_degree)` where `lon_degree = ilon / 1_000_000`.
pub fn segment_base_name(lon_degree: i32, lat_degree: i32) -> String {
    let lon_mod5 = lon_degree.rem_euclid(5);
    let lat_mod5 = lat_degree.rem_euclid(5);
    let lon = lon_degree - 180 - lon_mod5;
    let lat = lat_degree - 90 - lat_mod5;
    let slon = if lon < 0 {
        format!("W{}", -lon)
    } else {
        format!("E{lon}")
    };
    let slat = if lat < 0 {
        format!("S{}", -lat)
    } else {
        format!("N{lat}")
    };
    format!("{slon}_{slat}")
}

/// Parses a segment filename like `"E5_N50.rd5"` or `"W10_S5"` into `(lon_min, lat_min)`.
pub fn parse_segment_name(name: &str) -> Option<(i32, i32)> {
    let base = name.strip_suffix(".rd5").unwrap_or(name);
    let (lon_part, lat_part) = base.split_once('_')?;
    let parse_unsigned = |s: &str| -> Option<i32> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse::<i32>().ok()
    };
    let lon = if let Some(rest) = lon_part.strip_prefix('E') {
        parse_unsigned(rest)?
    } else {
        let rest = lon_part.strip_prefix('W')?;
        parse_unsigned(rest)?.checked_neg()?
    };
    let lat = if let Some(rest) = lat_part.strip_prefix('N') {
        parse_unsigned(rest)?
    } else {
        let rest = lat_part.strip_prefix('S')?;
        parse_unsigned(rest)?.checked_neg()?
    };
    Some((lon, lat))
}

/// Random-access reader over a single `.rd5` segment file.
pub trait SegmentReader: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &str;
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// Provider of `.rd5` routing segment files (native disk, in-memory, or HTTP/WASM).
pub trait SegmentSource: Send + Sync + std::fmt::Debug {
    fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>>;
    fn list_segments(&self) -> Vec<SegmentBounds>;

    /// Returns segment bounds alongside an optional monotonic revision token that changes
    /// whenever the segment listing changes (allowing HTTP/MCP layers to cache serialized
    /// responses safely).
    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        (Arc::from(self.list_segments()), None)
    }

    /// Fast cache-only lookup returning segment bounds and revision token if the cached
    /// directory snapshot is already warm and still valid (never runs `read_dir`).
    fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
        None
    }

    /// Opens and parses a 5°×5° `PhysicalFile`. Implementations may cache parsed
    /// headers across routing requests.
    fn open_physical_file(
        &self,
        base_name: &str,
        expected_lookup_version: Option<i16>,
    ) -> Result<Option<Arc<PhysicalFile>>> {
        match self.open_segment(base_name)? {
            Some(reader) => Ok(Some(Arc::new(PhysicalFile::open(
                reader,
                expected_lookup_version,
            )?))),
            None => Ok(None),
        }
    }

    /// Opens and parses a 1°×1° `OsmFile` sub-index. Implementations may cache
    /// immutable `OsmFile` handles across routing requests.
    fn open_osm_file(
        &self,
        lon_degree: i32,
        lat_degree: i32,
        expected_lookup_version: Option<i16>,
    ) -> Result<Option<Arc<OsmFile>>> {
        let base = segment_base_name(lon_degree, lat_degree);
        match self.open_physical_file(&base, expected_lookup_version)? {
            Some(pf) => Ok(Some(Arc::new(OsmFile::open(&pf, lon_degree, lat_degree)?))),
            None => Ok(None),
        }
    }

    /// Reads and CRC32-verifies the 1/32° micro-tile payload for `sub_idx` inside `osmf`.
    /// Implementations may cache verified payloads across routing requests.
    fn read_verified_sub_tile(
        &self,
        osmf: &Arc<OsmFile>,
        sub_idx: usize,
    ) -> Result<Option<Arc<[u8]>>> {
        let Some(raw) = osmf.read_raw_sub_tile(sub_idx)? else {
            return Ok(None);
        };
        let payload = osmf.verify_sub_tile_crc(&raw)?;
        Ok(Some(Arc::from(payload)))
    }
}

/// In-memory `.rd5` segment reader (zero I/O, works on native & `wasm32`).
#[derive(Debug, Clone)]
pub struct MemorySegmentReader {
    name: String,
    data: Arc<[u8]>,
}

impl MemorySegmentReader {
    pub fn new(name: impl Into<String>, data: impl Into<Arc<[u8]>>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
        }
    }
}

impl SegmentReader for MemorySegmentReader {
    fn name(&self) -> &str {
        &self.name
    }

    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let start = usize::try_from(offset).map_err(|_| MapAccessError::CorruptFile {
            file: self.name.clone(),
            detail: format!("offset overflow: {offset}"),
        })?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| MapAccessError::CorruptFile {
                file: self.name.clone(),
                detail: "read length overflow".into(),
            })?;
        if end > self.data.len() {
            return Err(MapAccessError::CorruptFile {
                file: self.name.clone(),
                detail: format!(
                    "read past EOF: offset={start} len={} file_len={}",
                    buf.len(),
                    self.data.len()
                ),
            });
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }
}

/// In-memory map of `.rd5` segments keyed by base name (`"E5_N50"`).
#[derive(Debug, Default, Clone)]
pub struct MemorySegmentSource {
    segments: HashMap<String, Arc<[u8]>>,
}

impl MemorySegmentSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl AsRef<str>, data: impl Into<Arc<[u8]>>) {
        let base = name
            .as_ref()
            .strip_suffix(".rd5")
            .unwrap_or(name.as_ref())
            .to_owned();
        if !base.is_empty() {
            self.segments.insert(base, data.into());
        }
    }
}

impl SegmentSource for MemorySegmentSource {
    fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>> {
        Ok(self.segments.get(base_name).map(|data| {
            Arc::new(MemorySegmentReader::new(
                format!("{base_name}.rd5"),
                Arc::clone(data),
            )) as Arc<dyn SegmentReader>
        }))
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        let mut out = Vec::new();
        for (base, data) in &self.segments {
            if let Some((lon_min, lat_min)) = parse_segment_name(base) {
                out.push(SegmentBounds {
                    name: format!("{base}.rd5"),
                    lon_min,
                    lat_min,
                    lon_max: lon_min + 5,
                    lat_max: lat_min + 5,
                    size_bytes: data.len() as u64,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use std::collections::VecDeque;
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, RwLock};
    use std::time::SystemTime;

    #[cfg(unix)]
    use std::os::unix::fs::{FileExt, MetadataExt};

    /// Default bounded memory budget (64 MiB) for cross-request verified 1/32° micro-tile payloads.
    const DEFAULT_TILE_CACHE_BYTES: usize = 64 * 1024 * 1024;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct DirStamp {
        modified: Option<SystemTime>,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
    }

    impl DirStamp {
        fn from_path(path: &Path) -> Option<Self> {
            let meta = std::fs::metadata(path).ok()?;
            Some(Self {
                modified: meta.modified().ok(),
                #[cfg(unix)]
                dev: meta.dev(),
                #[cfg(unix)]
                ino: meta.ino(),
            })
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SegFileStamp {
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
    }

    impl SegFileStamp {
        fn from_meta(meta: &std::fs::Metadata) -> Self {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                #[cfg(unix)]
                dev: meta.dev(),
                #[cfg(unix)]
                ino: meta.ino(),
            }
        }
    }

    type SegmentScan = (Vec<SegmentBounds>, Vec<(String, SegFileStamp)>);

    #[derive(Debug, Clone)]
    struct CachedSegmentsList {
        scanned_at: std::time::Instant,
        dir_stamp: Option<DirStamp>,
        epoch: u64,
        revision: u64,
        list: Arc<[SegmentBounds]>,
        /// Per-file `(filename, stamp)` pairs so in-place overwrites/deletes invalidate
        /// the cached listing even when the parent directory mtime does not change.
        files: Arc<Vec<(String, SegFileStamp)>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileStamp {
        path: PathBuf,
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
    }

    #[derive(Debug, Default)]
    struct HeaderCache {
        physical: HashMap<String, (FileStamp, Arc<PhysicalFile>)>,
        osm: HashMap<(i32, i32), (FileStamp, Arc<OsmFile>)>,
    }

    type TileKey = (i32, i32, usize);

    #[derive(Debug)]
    struct CachedTile {
        owner: Arc<OsmFile>,
        payload: Option<Arc<[u8]>>,
        bytes: usize,
        access_gen: u64,
    }

    #[derive(Debug)]
    struct MicroTileLru {
        max_bytes: usize,
        used_bytes: usize,
        next_gen: u64,
        entries: HashMap<TileKey, CachedTile>,
        order: VecDeque<(TileKey, u64)>,
    }

    impl MicroTileLru {
        fn new(max_bytes: usize) -> Self {
            Self {
                max_bytes,
                used_bytes: 0,
                next_gen: 1,
                entries: HashMap::new(),
                order: VecDeque::new(),
            }
        }

        fn get(&mut self, key: TileKey, owner: &Arc<OsmFile>) -> Option<Option<Arc<[u8]>>> {
            let payload = {
                let entry = self.entries.get_mut(&key)?;
                if !Arc::ptr_eq(&entry.owner, owner) {
                    return None;
                }
                let g = self.next_gen;
                self.next_gen = self.next_gen.wrapping_add(1);
                entry.access_gen = g;
                self.order.push_back((key, g));
                entry.payload.clone()
            };
            if self.order.len() > self.entries.len().saturating_mul(4).max(1024) {
                self.compact_order();
            }
            Some(payload)
        }

        fn insert(&mut self, key: TileKey, owner: Arc<OsmFile>, payload: Option<Arc<[u8]>>) {
            if self.max_bytes == 0 {
                return;
            }
            let bytes = payload.as_ref().map_or(64, |p| p.len().saturating_add(64));
            if bytes > self.max_bytes {
                return;
            }
            if let Some(old) = self.entries.remove(&key) {
                self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
            }
            while self.used_bytes.saturating_add(bytes) > self.max_bytes {
                let Some((evict_key, evict_gen)) = self.order.pop_front() else {
                    break;
                };
                if let Some(cur) = self.entries.get(&evict_key)
                    && cur.access_gen == evict_gen
                    && let Some(removed) = self.entries.remove(&evict_key)
                {
                    self.used_bytes = self.used_bytes.saturating_sub(removed.bytes);
                }
            }
            let g = self.next_gen;
            self.next_gen = self.next_gen.wrapping_add(1);
            self.used_bytes = self.used_bytes.saturating_add(bytes);
            self.entries.insert(
                key,
                CachedTile {
                    owner,
                    payload,
                    bytes,
                    access_gen: g,
                },
            );
            self.order.push_back((key, g));
            if self.order.len() > self.entries.len().saturating_mul(4).max(1024) {
                self.compact_order();
            }
        }

        fn compact_order(&mut self) {
            let entries = &self.entries;
            self.order
                .retain(|(k, g)| entries.get(k).is_some_and(|e| e.access_gen == *g));
        }
    }

    #[derive(Debug)]
    pub struct FileSegmentReader {
        name: String,
        file: File,
        len: u64,
    }

    impl FileSegmentReader {
        pub fn open(path: &Path) -> Result<Self> {
            let file = File::open(path)?;
            let len = file.metadata()?.len();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown.rd5")
                .to_owned();
            Ok(Self { name, file, len })
        }
    }

    impl SegmentReader for FileSegmentReader {
        fn name(&self) -> &str {
            &self.name
        }

        fn len(&self) -> u64 {
            self.len
        }

        #[cfg(unix)]
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            self.file.read_exact_at(buf, offset)?;
            Ok(())
        }

        #[cfg(not(unix))]
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)?;
            Ok(())
        }
    }

    /// Native filesystem `.rd5` segment source supporting primary + optional secondary directory
    /// with metadata-validated cross-request caching of parsed `.rd5` headers, 1°×1° sub-indices,
    /// and a bounded LRU cache of CRC32-verified 1/32° micro-tile payloads.
    #[derive(Debug, Clone)]
    pub struct FileSegmentSource {
        primary_dir: PathBuf,
        cache: Arc<RwLock<HeaderCache>>,
        tile_cache: Option<Arc<Mutex<MicroTileLru>>>,
        segments_list_cache: Arc<RwLock<Option<CachedSegmentsList>>>,
        segments_list_epoch: Arc<AtomicU64>,
        segments_list_revision: Arc<AtomicU64>,
    }

    impl FileSegmentSource {
        pub fn new(primary_dir: impl Into<PathBuf>) -> Self {
            Self {
                primary_dir: primary_dir.into(),
                cache: Arc::new(RwLock::new(HeaderCache::default())),
                tile_cache: Some(Arc::new(Mutex::new(MicroTileLru::new(
                    DEFAULT_TILE_CACHE_BYTES,
                )))),
                segments_list_cache: Arc::new(RwLock::new(None)),
                segments_list_epoch: Arc::new(AtomicU64::new(0)),
                segments_list_revision: Arc::new(AtomicU64::new(1)),
            }
        }

        /// Explicitly invalidates the cached `list_segments()` directory snapshot (for example
        /// immediately after an on-demand `.rd5` download installs a new tile).
        pub fn invalidate_segments_list(&self) {
            self.segments_list_epoch.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut guard) = self.segments_list_cache.write() {
                *guard = None;
            }
        }

        fn cached_entry_if_valid(&self, epoch: u64) -> Option<CachedSegmentsList> {
            let entry = {
                let guard = self.segments_list_cache.read().ok()?;
                let entry = guard.as_ref()?;
                // Some mounted filesystems do not change the directory stamp on add.
                if entry.epoch != epoch || entry.scanned_at.elapsed().as_secs() >= 30 {
                    return None;
                }
                entry.clone()
            };
            let current_dir_stamp = DirStamp::from_path(&self.primary_dir);
            if entry.dir_stamp != current_dir_stamp {
                return None;
            }
            for (name, expected) in entry.files.iter() {
                let path = self.primary_dir.join(name);
                let Ok(meta) = std::fs::metadata(&path) else {
                    return None;
                };
                if !meta.is_file()
                    || SegFileStamp::from_meta(&meta) != *expected
                {
                    return None;
                }
            }
            Some(entry)
        }

        /// Fast non-scanning check: returns the cached segment list and revision if the
        /// directory/file metadata stamps and invalidation epoch still match.
        pub fn try_cached_segments_list(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
            let epoch = self.segments_list_epoch.load(Ordering::Acquire);
            let entry = self.cached_entry_if_valid(epoch)?;
            Some((entry.list, entry.revision))
        }

        fn scan_segments_dir(&self) -> Option<SegmentScan> {
            let entries = std::fs::read_dir(&self.primary_dir).ok()?;
            let mut out = Vec::new();
            let mut files = Vec::new();
            for entry in entries {
                let entry = entry.ok()?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("rd5") {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if let Some((lon_min, lat_min)) = parse_segment_name(name) {
                    let meta = match std::fs::metadata(&path) {
                        Ok(meta) if meta.is_file() => meta,
                        _ => continue,
                    };
                    let size_bytes = meta.len();
                    files.push((name.to_owned(), SegFileStamp::from_meta(&meta)));
                    out.push(SegmentBounds {
                        name: name.to_owned(),
                        lon_min,
                        lat_min,
                        lon_max: lon_min + 5,
                        lat_max: lat_min + 5,
                        size_bytes,
                    });
                }
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
            files.sort_by(|a, b| a.0.cmp(&b.0));
            Some((out, files))
        }

        /// Configures the maximum byte budget for the cross-request 1/32° micro-tile LRU cache.
        /// Passing `0` disables micro-tile caching with zero lock overhead.
        pub fn with_tile_cache_bytes(mut self, max_bytes: usize) -> Self {
            self.tile_cache =
                (max_bytes > 0).then(|| Arc::new(Mutex::new(MicroTileLru::new(max_bytes))));
            self
        }

        pub fn primary_dir(&self) -> &Path {
            &self.primary_dir
        }

        fn stamp_from_meta(path: PathBuf, meta: &std::fs::Metadata) -> FileStamp {
            FileStamp {
                path,
                len: meta.len(),
                modified: meta.modified().ok(),
                #[cfg(unix)]
                dev: meta.dev(),
                #[cfg(unix)]
                ino: meta.ino(),
            }
        }

        fn resolve_stamp(&self, base_name: &str) -> Option<FileStamp> {
            let path = self.primary_dir.join(format!("{base_name}.rd5"));
            let meta = std::fs::metadata(&path).ok()?;
            meta.is_file().then(|| Self::stamp_from_meta(path, &meta))
        }

        fn load_physical_cached(
            &self,
            base_name: &str,
            stamp: &FileStamp,
            expected_lookup_version: Option<i16>,
        ) -> Result<Arc<PhysicalFile>> {
            if let Ok(guard) = self.cache.read()
                && let Some((cached_stamp, pf)) = guard.physical.get(base_name)
                && cached_stamp == stamp
            {
                if let Some(expected) = expected_lookup_version
                    && expected != -1
                    && pf.lookup_version != expected
                {
                    return Err(MapAccessError::LookupVersionMismatch {
                        file: pf.reader.name().to_owned(),
                        expected,
                        found: pf.lookup_version,
                    });
                }
                return Ok(Arc::clone(pf));
            }
            let file = File::open(&stamp.path)?;
            let actual_meta = file.metadata()?;
            let actual_stamp = Self::stamp_from_meta(stamp.path.clone(), &actual_meta);
            let name = stamp
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown.rd5")
                .to_owned();
            let reader: Arc<dyn SegmentReader> = Arc::new(FileSegmentReader {
                name,
                file,
                len: actual_meta.len(),
            });
            let pf = Arc::new(PhysicalFile::open(reader, expected_lookup_version)?);
            if let Ok(mut guard) = self.cache.write() {
                guard
                    .physical
                    .insert(base_name.to_owned(), (actual_stamp, Arc::clone(&pf)));
            }
            Ok(pf)
        }
    }

    impl SegmentSource for FileSegmentSource {
        fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>> {
            let Some(stamp) = self.resolve_stamp(base_name) else {
                return Ok(None);
            };
            Ok(Some(Arc::new(FileSegmentReader::open(&stamp.path)?)))
        }

        fn open_physical_file(
            &self,
            base_name: &str,
            expected_lookup_version: Option<i16>,
        ) -> Result<Option<Arc<PhysicalFile>>> {
            let Some(stamp) = self.resolve_stamp(base_name) else {
                return Ok(None);
            };
            Ok(Some(self.load_physical_cached(
                base_name,
                &stamp,
                expected_lookup_version,
            )?))
        }

        fn open_osm_file(
            &self,
            lon_degree: i32,
            lat_degree: i32,
            expected_lookup_version: Option<i16>,
        ) -> Result<Option<Arc<OsmFile>>> {
            let base = segment_base_name(lon_degree, lat_degree);
            let Some(stamp) = self.resolve_stamp(&base) else {
                return Ok(None);
            };
            let key = (lon_degree, lat_degree);
            if let Ok(guard) = self.cache.read()
                && let Some((cached_stamp, osmf)) = guard.osm.get(&key)
                && cached_stamp == &stamp
            {
                // Still validate lookup_version if requested
                if let Some(expected) = expected_lookup_version
                    && expected != -1
                    && let Some((_, pf)) = guard.physical.get(&base)
                    && pf.lookup_version != expected
                {
                    return Err(MapAccessError::LookupVersionMismatch {
                        file: pf.reader.name().to_owned(),
                        expected,
                        found: pf.lookup_version,
                    });
                }
                return Ok(Some(Arc::clone(osmf)));
            }
            let pf = self.load_physical_cached(&base, &stamp, expected_lookup_version)?;
            let osmf = Arc::new(OsmFile::open(&pf, lon_degree, lat_degree)?);
            if let Ok(mut guard) = self.cache.write() {
                guard.osm.insert(key, (stamp, Arc::clone(&osmf)));
            }
            Ok(Some(osmf))
        }

        fn read_verified_sub_tile(
            &self,
            osmf: &Arc<OsmFile>,
            sub_idx: usize,
        ) -> Result<Option<Arc<[u8]>>> {
            let Some(tile_cache) = &self.tile_cache else {
                return match osmf.read_raw_sub_tile(sub_idx)? {
                    Some(raw) => Ok(Some(Arc::from(osmf.verify_sub_tile_crc(&raw)?))),
                    None => Ok(None),
                };
            };
            let key = (osmf.lon_degree, osmf.lat_degree, sub_idx);
            if let Ok(mut lru) = tile_cache.lock()
                && let Some(hit) = lru.get(key, osmf)
            {
                return Ok(hit);
            }
            let payload: Option<Arc<[u8]>> = match osmf.read_raw_sub_tile(sub_idx)? {
                Some(raw) => Some(Arc::from(osmf.verify_sub_tile_crc(&raw)?)),
                None => None,
            };
            // Only insert if `osmf` is still the current active owner for this degree square
            let is_current = self
                .cache
                .read()
                .ok()
                .and_then(|g| {
                    g.osm
                        .get(&(osmf.lon_degree, osmf.lat_degree))
                        .map(|(_, cur)| Arc::ptr_eq(cur, osmf))
                })
                .unwrap_or(false);
            if is_current && let Ok(mut lru) = tile_cache.lock() {
                lru.insert(key, Arc::clone(osmf), payload.clone());
            }
            Ok(payload)
        }

        fn list_segments(&self) -> Vec<SegmentBounds> {
            self.list_segments_cached().0.to_vec()
        }

        fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
            self.try_cached_segments_list()
        }

        fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
            let epoch = self.segments_list_epoch.load(Ordering::Acquire);
            if let Some(entry) = self.cached_entry_if_valid(epoch) {
                return (entry.list, Some(entry.revision));
            }
            let dir_stamp = DirStamp::from_path(&self.primary_dir);

            let Some((scanned_vec, files_vec)) = self.scan_segments_dir() else {
                // Never cache a transient read_dir/entry failure as an empty listing.
                return (Arc::from([]), None);
            };
            let scanned: Arc<[SegmentBounds]> = Arc::from(scanned_vec);
            let files = Arc::new(files_vec);
            let post_epoch = self.segments_list_epoch.load(Ordering::Acquire);
            let post_stamp = DirStamp::from_path(&self.primary_dir);
            if post_epoch == epoch
                && post_stamp == dir_stamp
                && let Ok(mut guard) = self.segments_list_cache.write()
            {
                // Re-check the epoch under the write lock so a racing invalidation can
                // never be overwritten by a stale scan, and allocate the revision while
                // holding the lock so revisions are monotonic with cache install order.
                if self.segments_list_epoch.load(Ordering::Acquire) == epoch {
                    if let Some(existing) = guard.as_mut()
                        && existing.epoch == epoch
                        && existing.dir_stamp == dir_stamp
                        && existing.files.as_slice() == files.as_slice()
                    {
                        // Keep the revision stable on identical periodic or concurrent scans.
                        existing.scanned_at = std::time::Instant::now();
                        return (Arc::clone(&existing.list), Some(existing.revision));
                    }
                    let revision = self.segments_list_revision.fetch_add(1, Ordering::AcqRel) + 1;
                    *guard = Some(CachedSegmentsList {
                        scanned_at: std::time::Instant::now(),
                        dir_stamp,
                        epoch,
                        revision,
                        list: Arc::clone(&scanned),
                        files,
                    });
                    return (scanned, Some(revision));
                }
            }
            (scanned, None)
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_refresh_finds_new_symlinks_even_with_unchanged_directory_stamp() {
        let dir = std::env::temp_dir().join(format!("segment-refresh-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = FileSegmentSource::new(&dir);
        let (initial, rev) = source.list_segments_cached();
        assert!(initial.is_empty());
        std::fs::write(dir.join("tile"), b"rd5").unwrap();
        std::os::unix::fs::symlink("tile", dir.join("E5_N50.rd5")).unwrap();
        let expire = || {
            let mut guard = source.segments_list_cache.write().unwrap();
            let entry = guard.as_mut().unwrap();
            entry.dir_stamp = DirStamp::from_path(&dir);
            entry.scanned_at -= std::time::Duration::from_secs(31);
        };
        expire();
        assert!(source.try_cached_segments_list().is_none());
        let (files, next_rev) = source.list_segments_cached();
        assert_ne!(rev, next_rev);
        assert_eq!(files[0].size_bytes, 3);
        expire();
        assert_eq!(source.list_segments_cached().1, next_rev);
        assert!(source.try_cached_segments_list().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{FileSegmentReader, FileSegmentSource};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_name_round_trip() {
        assert_eq!(segment_base_name(188, 140), "E5_N50");
        assert_eq!(segment_base_name(188, 139), "E5_N45");
        assert_eq!(segment_base_name(179, 89), "W5_S5");
        assert_eq!(parse_segment_name("E5_N50.rd5"), Some((5, 50)));
        assert_eq!(parse_segment_name("W10_S5.rd5"), Some((-10, -5)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn file_segment_source_caches_and_reuses_arc_handles() {
        let seg_dir = std::path::PathBuf::from("../../segments-full");
        if !seg_dir.join("E5_N50.rd5").is_file() {
            return;
        }
        let src = FileSegmentSource::new(&seg_dir);
        let a = src
            .open_osm_file(188, 140, None)
            .unwrap()
            .expect("E5_N50 present");
        let b = src
            .open_osm_file(188, 140, None)
            .unwrap()
            .expect("E5_N50 cached");
        assert!(
            Arc::ptr_eq(&a, &b),
            "second call should reuse cached Arc<OsmFile>"
        );

        // Verify verified micro-tile LRU reuses Arc<[u8]> payload on repeat read
        let t1 = src.read_verified_sub_tile(&a, 0).unwrap();
        let t2 = src.read_verified_sub_tile(&a, 0).unwrap();
        if let (Some(p1), Some(p2)) = (t1, t2) {
            assert!(
                Arc::ptr_eq(&p1, &p2),
                "second micro-tile read should hit LRU cache"
            );
        }
    }
}

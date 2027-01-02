//! Abstract `.rd5` segment storage (`SegmentSource` & `SegmentReader`) with
//! native filesystem and WASM-compatible in-memory implementations.

use std::collections::HashMap;
use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use brouter_codec::DecodedTile;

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

/// Validates and canonicalizes a 5°×5° segment tile name (e.g. `"E10_N50"` or `"E10_N50.rd5"`),
/// returning `(canonical_base, lon_min, lat_min)` when aligned on the 5° grid within
/// `[-180, 180) × [-90, 90)` and already in canonical form.
pub fn parse_canonical_segment_name(
    raw: &str,
    case_insensitive_suffix: bool,
) -> Option<(String, i32, i32)> {
    let trimmed = raw.trim();
    let base = if case_insensitive_suffix {
        if trimmed.len() > 4
            && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b".rd5")
        {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        }
    } else {
        trimmed.strip_suffix(".rd5").unwrap_or(trimmed)
    };
    let (lon, lat) = parse_segment_name(base)?;
    if lon.rem_euclid(5) != 0
        || lat.rem_euclid(5) != 0
        || !(-180..180).contains(&lon)
        || !(-90..90).contains(&lat)
    {
        return None;
    }
    let canonical = segment_base_name(lon + 180, lat + 90);
    if canonical != base {
        return None;
    }
    Some((canonical, lon, lat))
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

    /// Reads and decodes the 1/32° micro-tile `sub_idx` inside `osmf`. Implementations may cache
    /// decoded tiles across routing requests.
    fn read_tile(&self, osmf: &Arc<OsmFile>, sub_idx: usize) -> Result<Option<Arc<DecodedTile>>> {
        Ok(osmf.read_tile(sub_idx)?.map(Arc::new))
    }
}

/// In-memory `.rd5` segment reader (zero I/O, zero-copy `Arc<Vec<u8>>` backing, works on native & `wasm32`).
#[derive(Debug, Clone)]
pub struct MemorySegmentReader {
    name: String,
    data: Arc<Vec<u8>>,
}

impl MemorySegmentReader {
    pub fn new(name: impl Into<String>, data: impl Into<Arc<Vec<u8>>>) -> Self {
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
///
/// Stores each tile as `Arc<Vec<u8>>` so transferring an owned `Vec<u8>` into the source performs
/// zero byte copies (crucial on 32-bit `wasm32` where linear memory never shrinks).
#[derive(Debug, Default, Clone)]
pub struct MemorySegmentSource {
    segments: HashMap<String, Arc<Vec<u8>>>,
}

impl MemorySegmentSource {
    pub fn new() -> Self {
        Self::default()
    }

    fn normalize_base_name(name: &str) -> &str {
        if name.len() > 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".rd5") {
            &name[..name.len() - 4]
        } else {
            name
        }
    }

    /// Inserts or replaces a segment tile, explicitly dropping any previous buffer for the same
    /// canonical key before inserting the new one.
    pub fn insert(&mut self, name: impl AsRef<str>, data: impl Into<Arc<Vec<u8>>>) {
        let base = Self::normalize_base_name(name.as_ref()).to_owned();
        if !base.is_empty() {
            // Explicitly drop any previous allocation for this tile before inserting.
            drop(self.segments.remove(&base));
            self.segments.insert(base, data.into());
        }
    }

    /// Removes a segment tile by name (with or without `.rd5` suffix), returning its buffer if present.
    pub fn remove(&mut self, name: &str) -> Option<Arc<Vec<u8>>> {
        let base = Self::normalize_base_name(name);
        self.segments.remove(base)
    }

    /// Returns the byte length of a currently loaded tile, if present.
    pub fn segment_size(&self, name: &str) -> Option<u64> {
        let base = Self::normalize_base_name(name);
        self.segments.get(base).map(|d| d.len() as u64)
    }

    /// Returns the total bytes currently retained across all loaded tiles.
    pub fn total_bytes(&self) -> u64 {
        self.segments
            .values()
            .fold(0u64, |acc, d| acc.saturating_add(d.len() as u64))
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
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, RwLock};
    use std::time::SystemTime;

    #[cfg(unix)]
    use std::os::unix::fs::{FileExt, MetadataExt};

    use brouter_util::FastBuildHasher;

    use crate::osm_file::next_instance_id;

    /// Default memory budget for decoded 1/32° micro-tiles shared between requests.
    const DEFAULT_TILE_CACHE_BYTES: usize = 128 * 1024 * 1024;
    /// Maximum number of independent SIEVE shards (power of two).
    const DEFAULT_SHARDS: usize = 8;
    /// Minimum per-shard budget, as dense city tiles take several hundred KiB decoded.
    const MIN_SHARD_BUDGET_BYTES: usize = 2 * 1024 * 1024;
    /// Fixed per-slot accounting overhead matching previous LRU budgeting.
    const TILE_SLOT_OVERHEAD: usize = 64;
    /// Sentinel index for empty intrusive FIFO list links in `TileShard`.
    const EMPTY_SLOT: u32 = u32::MAX;

    /// Packed 30-bit tile key: `[lon_degree: 9 bits (0..360) | lat_degree: 8 bits (0..180) | sub_idx: 13 bits (0..6400)]`.
    type PackedTileKey = u32;
    const SUB_IDX_MAX: u32 = 6400; // supports both divisor=32 (1024) and divisor=80 (6400)
    const LAT_SHIFT: u32 = 13;
    const LON_SHIFT: u32 = 21;

    #[inline]
    fn pack_tile_key(lon_degree: i32, lat_degree: i32, sub_idx: usize) -> Option<PackedTileKey> {
        if !(0..360).contains(&lon_degree) || !(0..180).contains(&lat_degree) {
            return None;
        }
        let sub = u32::try_from(sub_idx).ok()?;
        if sub >= SUB_IDX_MAX {
            return None;
        }
        Some(((lon_degree as u32) << LON_SHIFT) | ((lat_degree as u32) << LAT_SHIFT) | sub)
    }

    #[inline]
    fn tile_key_hash(key: PackedTileKey) -> u64 {
        let mut z = u64::from(key).wrapping_mul(0x517c_c1b7_2722_0a95);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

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
        fn describes(&self, opened: &FileStamp) -> bool {
            #[cfg(unix)]
            if (self.dev, self.ino) != (opened.dev, opened.ino) {
                return false;
            }
            self.len == opened.len && self.modified == opened.modified
        }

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
        stamps_validated_at: std::time::Instant,
        dir_stamp: Option<DirStamp>,
        epoch: u64,
        revision: u64,
        list: Arc<[SegmentBounds]>,
        /// Per-file `(filename, stamp)` pairs so in-place overwrites/deletes invalidate
        /// the cached listing even when the parent directory mtime does not change.
        files: Arc<Vec<(String, SegFileStamp)>>,
    }

    /// Per-file stamp checks are throttled to this interval on hot route-cache lookups;
    /// directory stamps are still checked on every call.
    const SEGMENT_STAMP_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

    enum CachedEntryState {
        Fresh(CachedSegmentsList),
        Stale(CachedSegmentsList),
        Invalid,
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
        osm: HashMap<(i32, i32), CachedOsmHeader, FastBuildHasher>,
    }

    #[derive(Debug)]
    struct CachedOsmHeader {
        stamp: FileStamp,
        file: Arc<OsmFile>,
        lookup_version: i16,
    }

    impl CachedOsmHeader {
        fn open(&self, expected: Option<i16>) -> Result<Arc<OsmFile>> {
            FileSegmentSource::validate_lookup_version(
                self.file.filename.as_deref().unwrap_or_default(),
                self.lookup_version,
                expected,
            )?;
            Ok(Arc::clone(&self.file))
        }
    }

    /// Number of cache-line-padded stat stripes for concurrent `RwLock` read hits.
    const DEFAULT_STAT_STRIPES: usize = 16;

    static NEXT_STAT_STRIPE: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    std::thread_local! {
        static STAT_STRIPE: usize = NEXT_STAT_STRIPE.fetch_add(1, Ordering::Relaxed);
    }

    /// Cache-line-padded per-thread counter stripe so concurrent `RwLock` read hits never bounce
    /// a shared cache line across cores.
    #[repr(align(64))]
    #[derive(Debug)]
    struct StatStripe {
        hits: AtomicU64,
        misses: AtomicU64,
    }

    /// Snapshot of the cross-request decoded micro-tile SIEVE cache occupancy and counters.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct TileCacheStats {
        /// Number of decoded micro-tiles currently resident in the cache.
        pub entries: usize,
        /// Total budgeted bytes currently occupied by cached tiles and slot overhead.
        pub used_bytes: usize,
        /// Cumulative cache lookups served from memory.
        pub hits: u64,
        /// Cumulative cache lookups that missed and required decoding from `.rd5`.
        pub misses: u64,
        /// Cumulative tile slots evicted to satisfy the byte budget.
        pub evictions: u64,
    }

    #[derive(Debug)]
    struct TileSlot {
        key: PackedTileKey,
        owner_id: u64,
        tile: Arc<DecodedTile>,
        bytes: usize,
        referenced: AtomicBool,
        prev: u32,
        next: u32,
    }

    #[derive(Debug)]
    struct TileShard {
        max_bytes: usize,
        used_bytes: usize,
        slots: Vec<Option<TileSlot>>,
        index: HashMap<PackedTileKey, usize, FastBuildHasher>,
        free: Vec<u32>,
        /// Intrusive doubly-linked FIFO list: new tiles enter at `head`, eviction scans from `tail` toward `head` via `prev`.
        head: u32,
        tail: u32,
        hand: u32,
        evictions: u64,
    }

    impl TileShard {
        fn new(max_bytes: usize) -> Self {
            Self {
                max_bytes,
                used_bytes: 0,
                slots: Vec::new(),
                index: HashMap::with_hasher(FastBuildHasher),
                free: Vec::new(),
                head: EMPTY_SLOT,
                tail: EMPTY_SLOT,
                hand: EMPTY_SLOT,
                evictions: 0,
            }
        }

        #[inline]
        fn get(&self, key: PackedTileKey, owner_id: u64) -> Option<Arc<DecodedTile>> {
            let &idx = self.index.get(&key)?;
            let slot = self.slots[idx].as_ref()?;
            if slot.owner_id != owner_id {
                return None;
            }
            // Shared-lock hit: dirty-avoiding write prevents MESI cache-line bouncing on hot tiles.
            if !slot.referenced.load(Ordering::Relaxed) {
                slot.referenced.store(true, Ordering::Relaxed);
            }
            Some(Arc::clone(&slot.tile))
        }

        #[inline]
        fn push_head(&mut self, idx: u32) {
            let old_head = self.head;
            let slot = self.slots[idx as usize].as_mut().unwrap();
            slot.prev = EMPTY_SLOT;
            slot.next = old_head;
            if old_head != EMPTY_SLOT {
                self.slots[old_head as usize].as_mut().unwrap().prev = idx;
            } else {
                self.tail = idx;
            }
            self.head = idx;
        }

        #[inline]
        fn unlink(&mut self, idx: u32) {
            let (prev, next) = {
                let slot = self.slots[idx as usize].as_ref().unwrap();
                (slot.prev, slot.next)
            };
            if prev != EMPTY_SLOT {
                self.slots[prev as usize].as_mut().unwrap().next = next;
            } else {
                self.head = next;
            }
            if next != EMPTY_SLOT {
                self.slots[next as usize].as_mut().unwrap().prev = prev;
            } else {
                self.tail = prev;
            }
            if self.hand == idx {
                self.hand = prev;
            }
        }

        /// SIEVE eviction (Zhang et al., USENIX NSDI 2024): walks live FIFO entries from `hand`
        /// (wrapping to `tail`) toward `head` without touching `None` tombstones.
        fn evict_one(&mut self) -> bool {
            if self.tail == EMPTY_SLOT {
                self.hand = EMPTY_SLOT;
                return false;
            }
            let mut cursor = if self.hand == EMPTY_SLOT {
                self.tail
            } else {
                self.hand
            };
            while let Some(slot) = self.slots[cursor as usize].as_ref() {
                if !slot.referenced.swap(false, Ordering::Relaxed) {
                    self.hand = slot.prev;
                    self.unlink(cursor);
                    let removed = self.slots[cursor as usize].take().unwrap();
                    self.index.remove(&removed.key);
                    self.used_bytes = self.used_bytes.saturating_sub(removed.bytes);
                    self.free.push(cursor);
                    self.evictions = self.evictions.saturating_add(1);
                    return true;
                }
                cursor = if slot.prev == EMPTY_SLOT {
                    self.tail
                } else {
                    slot.prev
                };
            }
            false
        }

        fn insert(&mut self, key: PackedTileKey, owner_id: u64, tile: Arc<DecodedTile>) {
            let bytes = tile.memory_bytes().saturating_add(TILE_SLOT_OVERHEAD);
            if self.max_bytes == 0 || bytes > self.max_bytes {
                return;
            }
            if let Some(&existing_idx) = self.index.get(&key) {
                if let Some(existing) = self.slots[existing_idx].as_ref() {
                    // Never allow an older OsmFile snapshot to overwrite a newer snapshot's entry.
                    if existing.owner_id > owner_id {
                        return;
                    }
                    // Duplicate miss for the same snapshot: keep the existing entry (and its
                    // hot status) rather than replacing it with an unreferenced copy.
                    if existing.owner_id == owner_id {
                        if !existing.referenced.load(Ordering::Relaxed) {
                            existing.referenced.store(true, Ordering::Relaxed);
                        }
                        return;
                    }
                }
                self.unlink(existing_idx as u32);
                if let Some(old) = self.slots[existing_idx].take() {
                    self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
                }
                self.index.remove(&key);
                self.free.push(existing_idx as u32);
            }
            while bytes > self.max_bytes.saturating_sub(self.used_bytes) {
                if !self.evict_one() {
                    return;
                }
            }
            if bytes > self.max_bytes.saturating_sub(self.used_bytes) {
                return;
            }
            let slot = TileSlot {
                key,
                owner_id,
                tile,
                bytes,
                referenced: AtomicBool::new(false),
                prev: EMPTY_SLOT,
                next: EMPTY_SLOT,
            };
            let idx = if let Some(free_idx) = self.free.pop() {
                self.slots[free_idx as usize] = Some(slot);
                free_idx
            } else {
                let new_idx = self.slots.len();
                if new_idx >= EMPTY_SLOT as usize {
                    return;
                }
                self.slots.push(Some(slot));
                new_idx as u32
            };
            self.push_head(idx);
            self.index.insert(key, idx as usize);
            self.used_bytes = self.used_bytes.saturating_add(bytes);
        }
    }

    #[repr(align(64))]
    #[derive(Debug)]
    struct PaddedShard(RwLock<TileShard>);

    #[derive(Debug)]
    struct ShardedTileClock {
        shards: Box<[PaddedShard]>,
        shard_mask: usize,
        stripes: Box<[StatStripe]>,
        stripe_mask: usize,
    }

    impl ShardedTileClock {
        fn shard_count_for(max_bytes: usize) -> usize {
            let mut shards = 1usize;
            while shards < DEFAULT_SHARDS && max_bytes / (shards * 2) >= MIN_SHARD_BUDGET_BYTES {
                shards *= 2;
            }
            shards
        }

        fn new(max_bytes: usize) -> Self {
            let count = Self::shard_count_for(max_bytes);
            let base = max_bytes / count;
            let rem = max_bytes % count;
            let shards = (0..count)
                .map(|i| PaddedShard(RwLock::new(TileShard::new(base + usize::from(i < rem)))))
                .collect::<Vec<_>>()
                .into_boxed_slice();
            let stripe_count = if count > 1 { DEFAULT_STAT_STRIPES } else { 1 };
            let stripes = (0..stripe_count)
                .map(|_| StatStripe {
                    hits: AtomicU64::new(0),
                    misses: AtomicU64::new(0),
                })
                .collect::<Vec<_>>()
                .into_boxed_slice();
            Self {
                shards,
                shard_mask: count - 1,
                stripes,
                stripe_mask: stripe_count - 1,
            }
        }

        #[inline]
        fn shard_for(&self, key: PackedTileKey) -> &RwLock<TileShard> {
            let idx = (tile_key_hash(key) as usize) & self.shard_mask;
            &self.shards[idx].0
        }

        #[inline]
        fn get(&self, key: PackedTileKey, owner_id: u64) -> Option<Arc<DecodedTile>> {
            let hit = {
                let shard = self.shard_for(key).read().ok()?;
                shard.get(key, owner_id)
            };
            let stripe_idx = STAT_STRIPE.with(|&i| i) & self.stripe_mask;
            if hit.is_some() {
                self.stripes[stripe_idx].hits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.stripes[stripe_idx].misses.fetch_add(1, Ordering::Relaxed);
            }
            hit
        }

        #[inline]
        fn insert(
            &self,
            key: PackedTileKey,
            file: &OsmFile,
            cache_id: u64,
            tile: Arc<DecodedTile>,
        ) {
            // Check under the shard lock so a miss from a retired header cannot evict
            // entries inserted by its replacement while that miss was reading from disk.
            if let Ok(mut shard) = self.shard_for(key).write()
                && file.tile_cache_owner.load(Ordering::Acquire) == cache_id
            {
                shard.insert(key, file.instance_id(), tile);
            }
        }

        fn stats(&self) -> TileCacheStats {
            let mut entries = 0usize;
            let mut used_bytes = 0usize;
            let mut evictions = 0u64;
            for shard in &self.shards {
                if let Ok(guard) = shard.0.read() {
                    entries += guard.index.len();
                    used_bytes += guard.used_bytes;
                    evictions = evictions.saturating_add(guard.evictions);
                }
            }
            let mut hits = 0u64;
            let mut misses = 0u64;
            for stripe in &self.stripes {
                hits = hits.saturating_add(stripe.hits.load(Ordering::Relaxed));
                misses = misses.saturating_add(stripe.misses.load(Ordering::Relaxed));
            }
            TileCacheStats {
                entries,
                used_bytes,
                hits,
                misses,
                evictions,
            }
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

    /// Native filesystem `.rd5` segment source supporting metadata-validated cross-request
    /// caching of parsed `.rd5` headers, 1°×1° sub-indices, and a sharded SIEVE cache of
    /// decoded 1/32° micro-tiles.
    #[derive(Debug, Clone)]
    pub struct FileSegmentSource {
        primary_dir: PathBuf,
        cache_id: u64,
        cache: Arc<RwLock<HeaderCache>>,
        tile_cache: Option<Arc<ShardedTileClock>>,
        segments_list_cache: Arc<RwLock<Option<CachedSegmentsList>>>,
        segments_list_epoch: Arc<AtomicU64>,
        segments_list_revision: Arc<AtomicU64>,
        segments_list_refreshing: Arc<AtomicBool>,
        segments_list_scan: Arc<Mutex<()>>,
    }

    impl FileSegmentSource {
        pub fn new(primary_dir: impl Into<PathBuf>) -> Self {
            Self {
                primary_dir: primary_dir.into(),
                cache_id: next_instance_id(),
                cache: Arc::new(RwLock::new(HeaderCache::default())),
                tile_cache: Some(Arc::new(ShardedTileClock::new(DEFAULT_TILE_CACHE_BYTES))),
                segments_list_cache: Arc::new(RwLock::new(None)),
                segments_list_epoch: Arc::new(AtomicU64::new(0)),
                segments_list_revision: Arc::new(AtomicU64::new(1)),
                segments_list_refreshing: Arc::new(AtomicBool::new(false)),
                segments_list_scan: Arc::new(Mutex::new(())),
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

        /// Drops the cached listing if it does not describe the file that was just opened, so
        /// its revision never stands for map data that differs from what routes read.
        fn check_listing_covers(&self, base_name: &str, opened: &FileStamp) {
            let outdated = self.segments_list_cache.read().is_ok_and(|guard| {
                guard.as_ref().is_some_and(|entry| {
                    !entry.files.iter().any(|(name, stamp)| {
                        name.strip_suffix(".rd5") == Some(base_name) && stamp.describes(opened)
                    })
                })
            });
            if outdated {
                self.invalidate_segments_list();
            }
        }

        fn cached_entry_state(&self, epoch: u64, force_stamp_check: bool) -> CachedEntryState {
            let entry = {
                let guard = match self.segments_list_cache.read() {
                    Ok(guard) => guard,
                    Err(_) => return CachedEntryState::Invalid,
                };
                let Some(entry) = guard.as_ref() else {
                    return CachedEntryState::Invalid;
                };
                if entry.epoch != epoch {
                    return CachedEntryState::Invalid;
                }
                entry.clone()
            };
            let current_dir_stamp = DirStamp::from_path(&self.primary_dir);
            if entry.dir_stamp != current_dir_stamp {
                return CachedEntryState::Invalid;
            }
            let now = std::time::Instant::now();
            if force_stamp_check
                || entry.stamps_validated_at.elapsed() >= SEGMENT_STAMP_CHECK_INTERVAL
            {
                for (name, expected) in entry.files.iter() {
                    let path = self.primary_dir.join(name);
                    let Ok(meta) = std::fs::metadata(&path) else {
                        return CachedEntryState::Invalid;
                    };
                    if !meta.is_file() || SegFileStamp::from_meta(&meta) != *expected {
                        return CachedEntryState::Invalid;
                    }
                }
                if let Ok(mut guard) = self.segments_list_cache.write()
                    && let Some(current) = guard.as_mut()
                    && current.epoch == epoch
                    && current.revision == entry.revision
                {
                    current.stamps_validated_at = now;
                }
            }
            // Some mounted filesystems do not change the directory stamp on add; the listing
            // TTL bounds how long a newly added tile can remain invisible.
            if entry.scanned_at.elapsed().as_secs() >= 30 {
                CachedEntryState::Stale(entry)
            } else {
                CachedEntryState::Fresh(entry)
            }
        }

        /// Fast non-scanning check: returns the cached segment list and revision if the
        /// directory/file metadata stamps and invalidation epoch still match.
        pub fn try_cached_segments_list(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
            let epoch = self.segments_list_epoch.load(Ordering::Acquire);
            let seen_revision = self.segments_list_revision.load(Ordering::Acquire);
            match self.cached_entry_state(epoch, true) {
                CachedEntryState::Fresh(entry) => Some((entry.list, entry.revision)),
                CachedEntryState::Stale(_) => None,
                CachedEntryState::Invalid => {
                    // Force the caller's following list_segments_cached() to rescan synchronously
                    // instead of trusting a valid-looking stamp timestamp. A listing that
                    // another thread installed meanwhile stays.
                    if let Ok(mut guard) = self.segments_list_cache.write()
                        && guard.as_ref().is_some_and(|entry| entry.revision <= seen_revision)
                    {
                        // A scan that is still running may have seen the old files.
                        self.segments_list_epoch.fetch_add(1, Ordering::AcqRel);
                        *guard = None;
                    }
                    None
                }
            }
        }

        fn spawn_segments_list_refresh(&self, epoch: u64) {
            if self.segments_list_refreshing.swap(true, Ordering::AcqRel) {
                return;
            }
            struct ResetOnDrop(Arc<AtomicBool>);
            impl Drop for ResetOnDrop {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let reset = ResetOnDrop(Arc::clone(&self.segments_list_refreshing));
            let source = self.clone();
            let _ = std::thread::Builder::new()
                .name("segment-list-refresh".into())
                .spawn(move || {
                    let _reset = reset;
                    let _scan = source
                        .segments_list_scan
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if source.segments_list_epoch.load(Ordering::Acquire) == epoch {
                        let _ = source.scan_and_install_segments_list(epoch);
                    }
                });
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

        fn scan_and_install_segments_list(&self, epoch: u64) -> (Arc<[SegmentBounds]>, Option<u64>) {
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
                        let now = std::time::Instant::now();
                        existing.scanned_at = now;
                        existing.stamps_validated_at = now;
                        return (Arc::clone(&existing.list), Some(existing.revision));
                    }
                    let revision = self.segments_list_revision.fetch_add(1, Ordering::AcqRel) + 1;
                    let now = std::time::Instant::now();
                    *guard = Some(CachedSegmentsList {
                        scanned_at: now,
                        stamps_validated_at: now,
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

        /// Configures the maximum byte budget for the cross-request 1/32° micro-tile SIEVE cache.
        /// Passing `0` disables micro-tile caching with zero lock overhead.
        pub fn with_tile_cache_bytes(mut self, max_bytes: usize) -> Self {
            self.tile_cache = (max_bytes > 0).then(|| Arc::new(ShardedTileClock::new(max_bytes)));
            self
        }

        pub fn primary_dir(&self) -> &Path {
            &self.primary_dir
        }

        /// Returns a snapshot of decoded micro-tile cache occupancy and cumulative hit/miss/eviction counters.
        ///
        /// Returns all zeroes when micro-tile caching is disabled (`with_tile_cache_bytes(0)`).
        pub fn tile_cache_stats(&self) -> TileCacheStats {
            self.tile_cache
                .as_ref()
                .map_or_else(TileCacheStats::default, |c| c.stats())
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

        fn validate_lookup_version(
            file: &str,
            found: i16,
            expected_lookup_version: Option<i16>,
        ) -> Result<()> {
            if let Some(expected) = expected_lookup_version
                && expected != -1
                && found != expected
            {
                return Err(MapAccessError::LookupVersionMismatch {
                    file: file.to_owned(),
                    expected,
                    found,
                });
            }
            Ok(())
        }

        fn load_physical_locked(
            guard: &mut HeaderCache,
            base_name: &str,
            stamp: &FileStamp,
            expected_lookup_version: Option<i16>,
        ) -> Result<(FileStamp, Arc<PhysicalFile>)> {
            if let Some((cached_stamp, pf)) = guard.physical.get(base_name)
                && cached_stamp == stamp
            {
                Self::validate_lookup_version(
                    pf.reader.name(),
                    pf.lookup_version,
                    expected_lookup_version,
                )?;
                return Ok((cached_stamp.clone(), Arc::clone(pf)));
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
            let previous = guard.physical.insert(
                base_name.to_owned(),
                (actual_stamp.clone(), Arc::clone(&pf)),
            );
            if let Some((previous_stamp, _)) = previous
                && previous_stamp != actual_stamp
                && let Some((lon, lat)) = parse_segment_name(base_name)
                && (-180..180).contains(&lon)
                && (-90..90).contains(&lat)
            {
                // Every degree square in the segment shares this file stamp.
                for ilon in (lon + 180)..(lon + 185) {
                    for ilat in (lat + 90)..(lat + 95) {
                        let key = (ilon, ilat);
                        if let Some(cached) = guard.osm.get(&key)
                            && cached.stamp == previous_stamp
                        {
                            cached.file.tile_cache_owner.store(0, Ordering::Release);
                            guard.osm.remove(&key);
                        }
                    }
                }
            }
            Ok((actual_stamp, pf))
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
            if let Ok(guard) = self.cache.read()
                && let Some((cached_stamp, pf)) = guard.physical.get(base_name)
                && cached_stamp == &stamp
            {
                Self::validate_lookup_version(
                    pf.reader.name(),
                    pf.lookup_version,
                    expected_lookup_version,
                )?;
                return Ok(Some(Arc::clone(pf)));
            }
            let mut guard = self
                .cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(stamp) = self.resolve_stamp(base_name) else {
                return Ok(None);
            };
            let (_, pf) =
                Self::load_physical_locked(&mut guard, base_name, &stamp, expected_lookup_version)?;
            Ok(Some(pf))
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
                && let Some(cached) = guard.osm.get(&key)
                && cached.stamp == stamp
            {
                self.check_listing_covers(&base, &stamp);
                return cached.open(expected_lookup_version).map(Some);
            }
            let mut guard = self
                .cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(stamp) = self.resolve_stamp(&base) else {
                return Ok(None);
            };
            if let Some(cached) = guard.osm.get(&key)
                && cached.stamp == stamp
            {
                self.check_listing_covers(&base, &stamp);
                return cached.open(expected_lookup_version).map(Some);
            }
            let (actual_stamp, pf) =
                Self::load_physical_locked(&mut guard, &base, &stamp, expected_lookup_version)?;
            self.check_listing_covers(&base, &actual_stamp);
            let osmf = Arc::new(OsmFile::open(&pf, lon_degree, lat_degree)?);
            osmf.tile_cache_owner
                .store(self.cache_id, Ordering::Release);
            if let Some(old) = guard.osm.insert(
                key,
                CachedOsmHeader {
                    stamp: actual_stamp,
                    file: Arc::clone(&osmf),
                    lookup_version: pf.lookup_version,
                },
            ) {
                old.file.tile_cache_owner.store(0, Ordering::Release);
            }
            Ok(Some(osmf))
        }

        fn read_tile(
            &self,
            osmf: &Arc<OsmFile>,
            sub_idx: usize,
        ) -> Result<Option<Arc<DecodedTile>>> {
            // Skip empty tiles without touching the cache.
            if !osmf.has_sub_tile(sub_idx)? {
                return Ok(None);
            }
            let slot = self
                .tile_cache
                .as_ref()
                .zip(pack_tile_key(osmf.lon_degree, osmf.lat_degree, sub_idx));
            if let Some((cache, key)) = slot
                && let Some(hit) = cache.get(key, osmf.instance_id())
            {
                return Ok(Some(hit));
            }
            let tile = osmf.read_tile(sub_idx)?.map(Arc::new);
            if let (Some((cache, key)), Some(tile)) = (slot, &tile) {
                cache.insert(key, osmf, self.cache_id, Arc::clone(tile));
            }
            Ok(tile)
        }

        fn list_segments(&self) -> Vec<SegmentBounds> {
            self.list_segments_cached().0.to_vec()
        }

        fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
            self.try_cached_segments_list()
        }

        fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
            let epoch = self.segments_list_epoch.load(Ordering::Acquire);
            match self.cached_entry_state(epoch, false) {
                CachedEntryState::Fresh(entry) => (entry.list, Some(entry.revision)),
                CachedEntryState::Stale(entry) => {
                    // Keep serving the previous revision while one background thread refreshes.
                    self.spawn_segments_list_refresh(epoch);
                    (entry.list, Some(entry.revision))
                }
                CachedEntryState::Invalid => {
                    // Requests that arrive together share one scan of a slow mounted bucket.
                    let _scan = self
                        .segments_list_scan
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let epoch = self.segments_list_epoch.load(Ordering::Acquire);
                    match self.cached_entry_state(epoch, false) {
                        CachedEntryState::Fresh(entry) | CachedEntryState::Stale(entry) => {
                            (entry.list, Some(entry.revision))
                        }
                        CachedEntryState::Invalid => self.scan_and_install_segments_list(epoch),
                    }
                }
            }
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
        // The expired listing is served while a background refresh scans the directory.
        let (stale_files, stale_rev) = source.list_segments_cached();
        assert_eq!(stale_rev, rev);
        assert!(stale_files.is_empty());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (files, next_rev) = loop {
            let (files, next_rev) = source.list_segments_cached();
            if next_rev != rev {
                break (files, next_rev);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background listing refresh did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_ne!(rev, next_rev);
        assert_eq!(files[0].size_bytes, 3);
        expire();
        assert_eq!(source.list_segments_cached().1, next_rev);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while source.try_cached_segments_list().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "background listing refresh did not refresh the same revision"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(source.list_segments_cached().1, next_rev);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaced_tile_invalidates_cached_listing_immediately() {
        let dir = std::env::temp_dir().join(format!("segment-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("E5_N50.rd5"), vec![1u8; 10]).unwrap();
        let source = FileSegmentSource::new(&dir);
        let (initial, rev) = source.list_segments_cached();
        assert_eq!(initial[0].size_bytes, 10);
        std::fs::write(dir.join("E5_N50.rd5"), vec![2u8; 20]).unwrap();
        // The strict fast path checks per-file stamps immediately; the following cached call
        // rescans synchronously instead of serving the old snapshot.
        assert!(source.try_cached_segments_list().is_none());
        let (replaced, next_rev) = source.list_segments_cached();
        assert_eq!(replaced[0].size_bytes, 20);
        assert_ne!(next_rev, rev);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_insert_preserves_referenced_tile() {
        let make_tile = || {
            let encoded = brouter_codec::MicroCacheBuilder::new(0, 0, 32)
                .finish()
                .encode()
                .unwrap();
            Arc::new(DecodedTile::decode(&encoded, 0, 0, 32).unwrap())
        };
        let mut shard = TileShard::new(1024 * 1024);
        let key = pack_tile_key(180, 90, 0).unwrap();
        let first = make_tile();
        let dup = make_tile();

        shard.insert(key, 1, Arc::clone(&first));
        let idx = shard.index[&key];
        assert!(
            !shard.slots[idx].as_ref().unwrap().referenced.load(Ordering::Relaxed),
            "new entries start unreferenced under SIEVE"
        );

        let hit = shard.get(key, 1).unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        assert!(shard.slots[idx].as_ref().unwrap().referenced.load(Ordering::Relaxed));

        // Racing duplicate miss for the same (key, owner_id) must neither replace nor demote.
        shard.insert(key, 1, dup);
        let after = shard.get(key, 1).unwrap();
        assert!(Arc::ptr_eq(&first, &after));
        assert!(
            shard.slots[idx].as_ref().unwrap().referenced.load(Ordering::Relaxed),
            "duplicate insert must preserve referenced=true"
        );
        assert_eq!(shard.index.len(), 1);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{FileSegmentReader, FileSegmentSource, TileCacheStats};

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

    #[test]
    fn memory_segment_source_is_zero_copy_and_tracks_size() {
        let mut src = MemorySegmentSource::new();
        assert_eq!(src.total_bytes(), 0);

        let buf = vec![42u8; 1024];
        let orig_ptr = buf.as_ptr();
        let shared = Arc::new(buf);
        assert_eq!(shared.as_ptr(), orig_ptr, "Arc<Vec<u8>> must not copy bytes");

        src.insert("E5_N50.rd5", Arc::clone(&shared));
        assert_eq!(src.total_bytes(), 1024);
        assert_eq!(src.segment_size("E5_N50"), Some(1024));
        assert_eq!(src.segment_size("E5_N50.RD5"), Some(1024));

        // Replacing drops old tile and updates byte count
        let replacement = vec![7u8; 2048];
        let repl_ptr = replacement.as_ptr();
        src.insert("E5_N50.rd5", replacement);
        assert_eq!(src.total_bytes(), 2048);
        assert_eq!(Arc::strong_count(&shared), 1, "old tile must be dropped on replace");

        let removed = src.remove("E5_N50.rd5").expect("tile removed");
        assert_eq!(removed.as_ptr(), repl_ptr, "insert from Vec<u8> must be zero-copy");
        assert_eq!(src.total_bytes(), 0);
        assert!(src.segment_size("E5_N50").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn opening_a_replaced_or_new_tile_changes_the_listing_revision_at_once() {
        let tile = |payload_len: usize| {
            let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
            let mut cells = vec![None; 1024];
            cells[0] = Some(vec![0; payload_len]);
            tiles[0] = Some(cells);
            crate::rd5_diff::write_rd5_container(11, 1_700_000_000, 3, &tiles)
        };
        let dir = std::env::temp_dir().join(format!("segment-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("E5_N50.rd5"), tile(16)).unwrap();
        let src = FileSegmentSource::new(&dir);
        let first = src.list_segments_cached().1.expect("listed");
        src.open_osm_file(185, 140, None).unwrap().expect("tile");
        assert_eq!(src.list_segments_cached().1, Some(first), "unchanged tile");

        // Same directory entry, new content: neither the directory stamp nor the throttled
        // file check notices this yet.
        std::fs::write(dir.join("E5_N50.rd5"), tile(32)).unwrap();
        src.open_osm_file(185, 140, None).unwrap().expect("tile");
        let second = src.list_segments_cached().1.expect("listed");
        assert!(second > first, "a replaced tile must not keep the old revision");

        let _ = std::fs::remove_dir_all(&dir);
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

        // A repeated read must return the cached tile
        let t1 = src.read_tile(&a, 0).unwrap();
        let t2 = src.read_tile(&a, 0).unwrap();
        if let (Some(p1), Some(p2)) = (t1, t2) {
            assert!(
                Arc::ptr_eq(&p1, &p2),
                "second micro-tile read should hit SIEVE cache"
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn empty_sub_tile_skips_cache_and_stamp_reload_prevents_stale_overwrite() {
        use crate::rd5_diff::write_rd5_container_with_minor;
        use brouter_util::RawCoord;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brouter_source_test_{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();

        // Sub-tile `i` holds `first_len + i` nodes so every tile is recognizable.
        let build_rd5 = |version, first_len: i32| {
            let degree = |lat_degree: i32| {
                let mut subs = vec![None; 1024];
                for (i, slot) in subs.iter_mut().enumerate().take(16) {
                    let (lon_idx, lat_idx) = (180 * 32 + i as i32, lat_degree * 32);
                    let mut tile = brouter_codec::MicroCacheBuilder::new(lon_idx, lat_idx, 32);
                    for n in 0..first_len + i as i32 {
                        let node = RawCoord::new(lon_idx * 31_250 + n, lat_idx * 31_250);
                        tile.finish_node(node.pack_id());
                    }
                    *slot = Some(tile.finish().encode().unwrap());
                }
                subs
            };
            let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
            tiles[0] = Some(degree(90));
            tiles[1] = Some(degree(91));
            write_rd5_container_with_minor(version, 0, 1_700_000_000, 3, &tiles)
        };

        let seg_path = dir.join("E0_N0.rd5");
        std::fs::write(&seg_path, build_rd5(11, 1)).unwrap();

        // Small budget forces SIEVE eviction without rejecting single tiles
        let src = FileSegmentSource::new(&dir).with_tile_cache_bytes(1024);
        let old_osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
        let old_neighbor = src.open_osm_file(180, 91, None).unwrap().unwrap();

        // Empty sub-tile must return None without inserting any cache entry
        assert!(
            src.read_tile(&old_osmf, 1023)
                .unwrap()
                .is_none()
        );
        assert_eq!(src.tile_cache_stats(), TileCacheStats::default());

        // Out-of-bounds sub-tile must still return CorruptFile error
        assert!(matches!(
            src.read_tile(&old_osmf, 1024),
            Err(MapAccessError::CorruptFile { .. })
        ));

        // Populate several tiles and verify budget enforcement (<= 1024 bytes)
        for sub in 0..16 {
            let p = src.read_tile(&old_osmf, sub).unwrap().unwrap();
            assert_eq!(p.node_count(), 1 + sub);
        }
        let stats = src.tile_cache_stats();
        assert!(
            stats.entries > 0 && stats.used_bytes <= 1024,
            "entries={} used={}",
            stats.entries,
            stats.used_bytes
        );

        // Atomically replace segment file on disk with different length/content
        let tmp_path = dir.join("E0_N0.rd5.tmp");
        std::fs::write(&tmp_path, build_rd5(12, 40)).unwrap();
        std::fs::rename(&tmp_path, &seg_path).unwrap();

        let new_osmf = src.open_osm_file(180, 90, None).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&old_osmf, &new_osmf));
        assert!(new_osmf.instance_id() > old_osmf.instance_id());
        assert!(matches!(
            src.open_osm_file(180, 90, Some(11)),
            Err(MapAccessError::LookupVersionMismatch { found: 12, .. })
        ));

        // New reader gets new payload and caches it under new owner_id
        let new_p1 = src.read_tile(&new_osmf, 0).unwrap().unwrap();
        assert_eq!(new_p1.node_count(), 40);

        // Stale reader holding old_osmf still reads coherent old data, and MUST NOT overwrite new_osmf's entry
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for sub in 0..16 {
                    let old_p = src.read_tile(&old_osmf, sub).unwrap().unwrap();
                    assert_eq!(old_p.node_count(), 1 + sub);
                    let neighbor = src
                        .read_tile(&old_neighbor, sub)
                        .unwrap()
                        .unwrap();
                    assert_eq!(neighbor.node_count(), 1 + sub);
                }
            });
        });

        let new_p2 = src.read_tile(&new_osmf, 0).unwrap().unwrap();
        assert!(
            Arc::ptr_eq(&new_p1, &new_p2),
            "stale OsmFile read must not evict or overwrite newer OsmFile cache entry"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory with one file whose first degree square holds a tile of `nodes[i]` nodes at
    /// sub index `i`.
    #[cfg(not(target_arch = "wasm32"))]
    fn tiles_of_sizes(name: &str, nodes: &[usize]) -> std::path::PathBuf {
        let mut subs = vec![None; 1024];
        for (sub, &count) in nodes.iter().enumerate() {
            let (lon_idx, lat_idx) = (180 * 32 + sub as i32, 90 * 32);
            let mut tile = brouter_codec::MicroCacheBuilder::new(lon_idx, lat_idx, 32);
            let mut ids: Vec<u64> = (0..count as i32)
                .map(|n| {
                    let (dlon, dlat) = (n % 1_000, n / 1_000);
                    brouter_util::RawCoord::new(lon_idx * 31_250 + dlon, lat_idx * 31_250 + dlat)
                        .pack_id()
                })
                .collect();
            ids.sort_by_key(|&id| tile.shrink_id(id));
            ids.into_iter().for_each(|id| tile.finish_node(id));
            subs[sub] = Some(tile.finish().encode().unwrap());
        }
        let mut squares: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        squares[0] = Some(subs);
        let file = crate::rd5_diff::write_rd5_container(11, 1_700_000_000, 3, &squares);
        let dir = std::env::temp_dir().join(format!("tile-cache-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("E0_N0.rd5"), file).unwrap();
        dir
    }

    /// What one entry costs on top of the tile itself.
    #[cfg(not(target_arch = "wasm32"))]
    const SLOT_BYTES: usize = 64;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn recently_used_tiles_outlive_unused_ones() {
        let dir = tiles_of_sizes("recent", &[100; 6]);
        let source = FileSegmentSource::new(&dir);
        let file = source.open_osm_file(180, 90, None).unwrap().unwrap();
        let size = file.read_tile(0).unwrap().unwrap().memory_bytes() + SLOT_BYTES;
        // Room for four of the six equal tiles.
        let source = source.with_tile_cache_bytes(4 * size);
        let read = |sub| source.read_tile(&file, sub).unwrap().unwrap();
        let first: Vec<_> = (0..4).map(read).collect();
        read(4); // evicts tile 0
        read(1); // uses tile 1 again
        read(5); // must evict a tile that was not used since, not tile 1
        assert_eq!(
            (source.tile_cache_stats().entries, source.tile_cache_stats().used_bytes),
            (4, 4 * size)
        );
        assert!(Arc::ptr_eq(&first[1], &read(1)), "the tile in use was evicted");
        assert!(Arc::ptr_eq(&first[3], &read(3)), "more than needed was evicted");
        assert!(!Arc::ptr_eq(&first[2], &read(2)), "the unused tile is still cached");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn sieve_resists_one_hit_scan_bursts() {
        let dir = tiles_of_sizes("sieve-scan", &[100; 24]);
        let source = FileSegmentSource::new(&dir);
        let file = source.open_osm_file(180, 90, None).unwrap().unwrap();
        let size = file.read_tile(0).unwrap().unwrap().memory_bytes() + SLOT_BYTES;
        // Room for four equal tiles.
        let source = source.with_tile_cache_bytes(4 * size);
        let read = |sub| source.read_tile(&file, sub).unwrap().unwrap();

        let hot = read(0);
        let _ = (read(1), read(2), read(3));
        // Hit tile 0 once so it is promoted while newly scanned tiles enter unreferenced.
        assert!(Arc::ptr_eq(&hot, &read(0)));

        // A burst of 20 one-hit-wonder tiles should demote and evict each other without
        // evicting the hot tile.
        for sub in 4..24 {
            let t = read(sub);
            assert_eq!(t.node_count(), 100);
        }

        let stats = source.tile_cache_stats();
        assert_eq!((stats.entries, stats.used_bytes), (4, 4 * size));
        assert!(
            Arc::ptr_eq(&hot, &read(0)),
            "hot tile should survive a burst of one-hit scans under SIEVE"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn tile_cache_stats_tracks_hits_misses_and_evictions() {
        let dir = tiles_of_sizes("stats", &[100; 4]);
        let base = FileSegmentSource::new(&dir);
        let file = base.open_osm_file(180, 90, None).unwrap().unwrap();
        let size = file.read_tile(0).unwrap().unwrap().memory_bytes() + SLOT_BYTES;

        // Disabled cache reports zeroes for all occupancy and counter fields.
        let disabled = base.clone().with_tile_cache_bytes(0);
        let _ = disabled.read_tile(&file, 0).unwrap().unwrap();
        assert_eq!(disabled.tile_cache_stats(), TileCacheStats::default());

        // Room for two equal tiles so reading four forces two evictions.
        let source = base.with_tile_cache_bytes(2 * size);
        let read = |sub| source.read_tile(&file, sub).unwrap();

        // Empty sub-tile skips the cache completely.
        assert!(read(1023).is_none());
        assert_eq!(source.tile_cache_stats(), TileCacheStats::default());

        // Two cold misses fill the cache.
        let _ = read(0).unwrap();
        let _ = read(1).unwrap();
        assert_eq!(
            source.tile_cache_stats(),
            TileCacheStats {
                entries: 2,
                used_bytes: 2 * size,
                hits: 0,
                misses: 2,
                evictions: 0,
            }
        );

        // Two repeat reads hit without evicting.
        let _ = read(0).unwrap();
        let _ = read(1).unwrap();
        assert_eq!(
            source.tile_cache_stats(),
            TileCacheStats {
                entries: 2,
                used_bytes: 2 * size,
                hits: 2,
                misses: 2,
                evictions: 0,
            }
        );

        // Reading two more tiles evicts the two resident ones.
        let _ = read(2).unwrap();
        let _ = read(3).unwrap();
        assert_eq!(
            source.tile_cache_stats(),
            TileCacheStats {
                entries: 2,
                used_bytes: 2 * size,
                hits: 2,
                misses: 4,
                evictions: 2,
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_reads_and_evictions_stay_coherent() {
        let dir = tiles_of_sizes("concurrent-sieve", &[100; 16]);
        let source = Arc::new(FileSegmentSource::new(&dir));
        let file = source.open_osm_file(180, 90, None).unwrap().unwrap();
        let size = file.read_tile(0).unwrap().unwrap().memory_bytes() + SLOT_BYTES;
        let budget = 6 * size;
        let source = Arc::new(FileSegmentSource::new(&dir).with_tile_cache_bytes(budget));
        let file = source.open_osm_file(180, 90, None).unwrap().unwrap();

        // Pre-warm two hot tiles.
        let hot0 = source.read_tile(&file, 0).unwrap().unwrap();
        let hot1 = source.read_tile(&file, 1).unwrap().unwrap();

        std::thread::scope(|s| {
            for tid in 0..6usize {
                let source = Arc::clone(&source);
                let file = Arc::clone(&file);
                s.spawn(move || {
                    for iter in 0..400usize {
                        let sub = if tid < 4 {
                            iter % 2
                        } else {
                            (iter + tid * 3) % 16
                        };
                        let tile = source.read_tile(&file, sub).unwrap().unwrap();
                        assert_eq!(tile.node_count(), 100);
                    }
                });
            }
        });

        let stats = source.tile_cache_stats();
        assert!(stats.entries > 0 && stats.entries <= 6, "entries={}", stats.entries);
        assert!(stats.used_bytes <= budget, "used={} budget={budget}", stats.used_bytes);
        // Verify pointers remain valid after contention.
        assert_eq!(hot0.node_count(), 100);
        assert_eq!(hot1.node_count(), 100);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn cache_keeps_to_its_budget_and_takes_every_tile_that_fits() {
        // The last tile is about 1.5 MiB, as large as a very dense city.
        let nodes = [1, 2_000, 10, 500, 4_000, 90, 3, 1_200, 300_000];
        let dir = tiles_of_sizes("budget", &nodes);
        let plain = FileSegmentSource::new(&dir);
        let file = plain.open_osm_file(180, 90, None).unwrap().unwrap();
        let sizes: Vec<usize> = (0..nodes.len())
            .map(|sub| file.read_tile(sub).unwrap().unwrap().memory_bytes() + SLOT_BYTES)
            .collect();
        let largest = *sizes.iter().max().unwrap();
        assert!((1 << 20..2 << 20).contains(&largest), "{largest}");

        // From one that just fits the largest tile to budgets that are split into shards. Each
        // shard holds at least 2 MiB, so only tiles beyond that could ever be turned away.
        for budget in [largest, largest + 20_000, 3 << 20, 4 << 20, 16 << 20, 128 << 20] {
            let source = plain.clone().with_tile_cache_bytes(budget);
            for sub in (0..nodes.len()).chain((0..nodes.len()).rev()) {
                let read = || source.read_tile(&file, sub).unwrap().unwrap();
                let tile = read();
                assert!(Arc::ptr_eq(&tile, &read()), "tile {sub} not cached within {budget}");
                let stats = source.tile_cache_stats();
                assert!(stats.used_bytes <= budget, "{} bytes cached, budget {budget}", stats.used_bytes);
                assert!(stats.entries > 0);
            }
            if budget >= 16 << 20 {
                let all = (sizes.len(), sizes.iter().sum());
                let stats = source.tile_cache_stats();
                assert_eq!((stats.entries, stats.used_bytes), all, "budget {budget}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

//! Profile registry, compilation cache, and custom `.brf` upload store
//! matching `ProfileCache` and `ProfileUploadHandler`.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::hash::Hash;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use brouter_core::config::is_engine_variable;
use brouter_expressions::{CompiledProfile, ExprError, LookupMetadata, ProfileParamMeta};
use bytes::Bytes;
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::fs::TempFileGuard;
use crate::repository::{ProfileRepository, ProfileSourceVersion};

pub const CUSTOM_PREFIX: &str = "custom_";
pub const SHARED_PREFIX: &str = "shared_";
const MAX_PROFILE_BYTES: usize = 512 * 1024;
const MAX_BASE_CACHE_ENTRIES: usize = 256;
const MAX_OVERRIDE_CACHE_ENTRIES: usize = 128;
/// Limit for each of the two caches of compiled profiles. All bundled ones together count as
/// 3 MiB, but a single upload can count as 30 MiB.
const MAX_COMPILED_BYTES: usize = 64 << 20;
const MAX_MEMORY_CUSTOM_PROFILES: usize = 256;
const MAX_DISK_CUSTOM_PROFILES: usize = 20_000;
/// How long a profile count stays valid. Other instances can add files to a shared directory,
/// so the limit is approximate.
const DISK_PROFILE_COUNT_TTL: Duration = Duration::from_secs(600);

/// Built-in engine/parser global variables that routing or compilation may read even if a
/// `.brf` file does not explicitly assign them in `---context:global`.
const ENGINE_GLOBAL_VARS: &[&str] = &[
    "validForCars",
    "validForBikes",
    "validForFoot",
    "turnInstructionMode",
    "maxSpeed",
    "considerTurnRestrictions",
    "pass1coefficient",
    "pass2coefficient",
    "elevationpenaltybuffer",
    "elevationmaxbuffer",
    "elevationbufferreduce",
    "waypointCatchingRange",
    "use_dynamic_range",
    "showspeed",
    "showSpeedProfile",
    "inverseRouting",
    "showtime",
    "turnInstructionCatchingRange",
    "turnInstructionRoundabouts",
    "totalMass",
    "S_C_x",
    "C_r",
    "bikerPower",
    "consider_crossing",
    "crossing_Prio_H",
    "crossing_Prio_L",
    "cost_ToLeft_from_H_class1",
    "cost_ToLeft_from_H_class2",
    "cost_ToLeft_from_H_class3",
    "cost_ToLeft_from_H_class4",
    "cost_ToLeft_from_H_class5",
    "cost_ToLeft_from_H_class6",
    "cost_ToRight_from_H_class1",
    "cost_ToRight_from_H_class2",
    "cost_ToRight_from_H_class3",
    "cost_ToRight_from_H_class4",
    "cost_ToRight_from_H_class5",
    "cost_ToRight_from_H_class6",
    "turnAngleDecayTime",
    "f_roll",
    "f_air",
    "f_recup",
    "p_standby",
    "outside_temp",
    "recup_efficiency",
    "totalweight",
    "vmax",
    "leftWaySpeed",
    "rightWaySpeed",
    "check_start_way",
];

#[derive(Debug, Error)]
pub enum ProfileStoreError {
    #[error("profile not found: {0}")]
    NotFound(String),

    #[error("invalid profile name: {0}")]
    InvalidName(String),

    #[error("profile too large (max {MAX_PROFILE_BYTES} bytes)")]
    TooLarge,

    #[error("custom profile limit reached (max {MAX_DISK_CUSTOM_PROFILES})")]
    LimitReached,

    #[error("profile compilation error: {0}")]
    Compile(#[from] brouter_expressions::ExprError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("operation cancelled")]
    Cancelled,
}

/// JSON summary returned by `GET /api/profiles`.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileSummary {
    pub name: String,
    pub model: String,
    pub valid_for_bikes: bool,
    pub valid_for_cars: bool,
    pub valid_for_foot: bool,
    pub params: Vec<ProfileParamMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    name: String,
    overrides: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiskStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl DiskStamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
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
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SourceVersion {
    Disk(DiskStamp),
    Memory(u64),
}

impl SourceVersion {
    fn matches_public(&self, expected: &ProfileSourceVersion) -> bool {
        match (self, expected) {
            (
                Self::Disk(stamp),
                ProfileSourceVersion::Disk {
                    len,
                    modified,
                    #[cfg(unix)]
                    dev,
                    #[cfg(unix)]
                    ino,
                },
            ) => {
                stamp.len == *len
                    && stamp.modified == *modified
                    && {
                        #[cfg(unix)]
                        {
                            stamp.dev == *dev && stamp.ino == *ino
                        }
                        #[cfg(not(unix))]
                        {
                            true
                        }
                    }
            }
            (Self::Memory(a), ProfileSourceVersion::Memory(b)) => a == b,
            _ => false,
        }
    }
}

impl From<SourceVersion> for ProfileSourceVersion {
    fn from(version: SourceVersion) -> Self {
        match version {
            SourceVersion::Disk(stamp) => Self::Disk {
                len: stamp.len,
                modified: stamp.modified,
                #[cfg(unix)]
                dev: stamp.dev,
                #[cfg(unix)]
                ino: stamp.ino,
            },
            SourceVersion::Memory(gen_id) => Self::Memory(gen_id),
        }
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    version: SourceVersion,
    profile: Arc<CompiledProfile>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct BaseCache {
    entries: HashMap<String, BaseCacheEntry>,
    used_bytes: usize,
}

impl BaseCache {
    fn insert(&mut self, clean: &str, entry: BaseCacheEntry) {
        if let Some(old) = self.entries.remove(clean) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        if entry.bytes > MAX_COMPILED_BYTES {
            return;
        }
        while self.entries.len() >= MAX_BASE_CACHE_ENTRIES
            || (!self.entries.is_empty()
                && self.used_bytes.saturating_add(entry.bytes) > MAX_COMPILED_BYTES)
        {
            // Prefer evicting custom/shared profiles so built-in profiles stay hot.
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| k.starts_with(CUSTOM_PREFIX) || k.starts_with(SHARED_PREFIX))
                .min_by_key(|(_, v)| v.last_used.load(Ordering::Relaxed))
                .or_else(|| {
                    self.entries
                        .iter()
                        .min_by_key(|(_, v)| v.last_used.load(Ordering::Relaxed))
                })
                .map(|(k, _)| k.clone());
            let Some(k) = victim else { break };
            if let Some(removed) = self.entries.remove(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.bytes);
            }
        }
        self.used_bytes = self.used_bytes.saturating_add(entry.bytes);
        self.entries.insert(clean.to_owned(), entry);
    }
}

#[derive(Debug)]
struct OverrideCache {
    lru: FastLru<CacheKey, CacheEntry>,
    used_bytes: usize,
}

impl OverrideCache {
    fn new(max_len: usize) -> Self {
        Self {
            lru: FastLru::new(max_len),
            used_bytes: 0,
        }
    }

    fn get_lru(&mut self, key: &CacheKey) -> Option<&CacheEntry> {
        self.lru.get_lru(key)
    }

    fn retain_by_name(&mut self, name: &str) {
        let mut removed = 0usize;
        self.lru.retain(|k, v| {
            if k.name != name {
                true
            } else {
                removed = removed.saturating_add(v.bytes);
                false
            }
        });
        self.used_bytes = self.used_bytes.saturating_sub(removed);
    }

    fn insert(&mut self, key: CacheKey, entry: CacheEntry) {
        if let Some(old) = self.lru.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        if entry.bytes > MAX_COMPILED_BYTES {
            return;
        }
        while self.lru.map.len() >= self.lru.max_len
            || (!self.lru.map.is_empty()
                && self.used_bytes.saturating_add(entry.bytes) > MAX_COMPILED_BYTES)
        {
            let Some(evicted) = self.lru.remove_oldest() else {
                break;
            };
            self.used_bytes = self.used_bytes.saturating_sub(evicted.bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(entry.bytes);
        self.lru.insert(key, entry);
    }
}

#[derive(Debug)]
struct BaseCacheEntry {
    version: SourceVersion,
    profile: Arc<CompiledProfile>,
    known_override_keys: Arc<HashSet<String>>,
    /// Roughly how much memory `profile` and `known_override_keys` take.
    bytes: usize,
    last_used: AtomicU64,
}

impl BaseCacheEntry {
    fn new(version: SourceVersion, profile: Arc<CompiledProfile>, tick: u64) -> Self {
        let known_override_keys = Arc::new(collect_known_override_keys(&profile));
        // An eighth of the places in the set stays free, and strings are rounded up.
        let bytes = profile.memory_bytes()
            + known_override_keys.capacity() * (size_of::<String>() + 1) * 8 / 7
            + known_override_keys.iter().map(|key| key.len() + 32).sum::<usize>();
        Self {
            version,
            profile,
            known_override_keys,
            bytes,
            last_used: AtomicU64::new(tick),
        }
    }
}

fn count_profile_files(dir: &Path) -> std::io::Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|ft| ft.is_file())
            && entry.path().extension().and_then(|e| e.to_str()) == Some("brf")
        {
            count += 1;
        }
    }
    Ok(count)
}

fn collect_known_override_keys(profile: &CompiledProfile) -> HashSet<String> {
    let mut keys = HashSet::with_capacity(
        profile.way.var_names.len()
            + profile.node.var_names.len()
            + profile.declared_params.len()
            + ENGINE_GLOBAL_VARS.len(),
    );
    for k in profile.way.var_names.keys() {
        keys.insert(k.clone());
    }
    for k in profile.node.var_names.keys() {
        keys.insert(k.clone());
    }
    for p in &profile.declared_params {
        keys.insert(p.name.clone());
    }
    for &k in ENGINE_GLOBAL_VARS {
        keys.insert(k.to_owned());
    }
    keys
}

#[derive(Debug, Clone)]
enum FlightOutcome {
    Ok(Arc<CompiledProfile>, SourceVersion),
    Failed,
}

#[derive(Debug)]
struct CompileFlight {
    state: Mutex<Option<FlightOutcome>>,
    cvar: Condvar,
}

impl CompileFlight {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn wait(&self) -> FlightOutcome {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.is_none() {
            guard = self
                .cvar
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        guard.clone().unwrap_or(FlightOutcome::Failed)
    }
}

type FlightKey = (CacheKey, SourceVersion);
type BaseCompiled = (
    Arc<CompiledProfile>,
    Arc<HashSet<String>>,
    SourceVersion,
);

struct FlightGuard<'a> {
    in_flight: &'a Mutex<HashMap<FlightKey, Arc<CompileFlight>>>,
    key: FlightKey,
    flight: Arc<CompileFlight>,
    finished: bool,
}

impl<'a> FlightGuard<'a> {
    fn finish(mut self, outcome: FlightOutcome) {
        {
            let mut guard = self
                .flight
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(outcome);
            self.flight.cvar.notify_all();
        }
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&self.key);
        self.finished = true;
    }
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut guard = self
                .flight
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(FlightOutcome::Failed);
            }
            self.flight.cvar.notify_all();
        }
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&self.key);
    }
}

/// O(1) amortized LRU map using generation-tagged `VecDeque` lazy compaction.
#[derive(Debug)]
struct FastLru<K, V> {
    map: HashMap<K, (V, u64)>,
    order: VecDeque<(K, u64)>,
    next_gen: u64,
    max_len: usize,
}

impl<K: Eq + Hash + Clone, V> FastLru<K, V> {
    fn new(max_len: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next_gen: 1,
            max_len,
        }
    }

    fn get_lru<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let (owned_key, g) = {
            let (k, (_, access_gen)) = self.map.get_key_value(key)?;
            let _ = access_gen;
            (k.clone(), self.next_gen)
        };
        self.next_gen = self.next_gen.wrapping_add(1);
        if let Some((_, access_gen)) = self.map.get_mut(key) {
            *access_gen = g;
        }
        self.order.push_back((owned_key, g));
        if self.order.len() > self.map.len().saturating_mul(4).max(256) {
            self.compact_order();
        }
        self.map.get(key).map(|(v, _)| v)
    }

    fn retain(&mut self, mut f: impl FnMut(&K, &mut V) -> bool) {
        self.map.retain(|k, (v, _)| f(k, v));
        self.compact_order();
    }

    fn insert(&mut self, key: K, value: V) {
        if self.max_len == 0 {
            return;
        }
        let g = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        if let Some(entry) = self.map.get_mut(&key) {
            *entry = (value, g);
            self.order.push_back((key, g));
            if self.order.len() > self.map.len().saturating_mul(4).max(256) {
                self.compact_order();
            }
            return;
        }
        while self.map.len() >= self.max_len && self.remove_oldest().is_some() {}
        self.order.push_back((key.clone(), g));
        self.map.insert(key, (value, g));
        if self.order.len() > self.map.len().saturating_mul(4).max(256) {
            self.compact_order();
        }
    }

    /// Removes `key` if present and returns its value.
    fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let (value, _) = self.map.remove(key)?;
        self.compact_order();
        Some(value)
    }

    /// Removes and returns the oldest live entry, or `None` if empty.
    fn remove_oldest(&mut self) -> Option<V> {
        while let Some((oldest_key, oldest_gen)) = self.order.pop_front() {
            if self
                .map
                .get(&oldest_key)
                .is_some_and(|(_, cur_gen)| *cur_gen == oldest_gen)
            {
                return self.map.remove(&oldest_key).map(|(value, _)| value);
            }
        }
        None
    }

    #[cfg(test)]
    fn values(&self) -> impl Iterator<Item = &V> {
        self.map.values().map(|(value, _)| value)
    }

    fn compact_order(&mut self) {
        let map = &self.map;
        self.order
            .retain(|(k, g)| map.get(k).is_some_and(|(_, cur_g)| *cur_g == *g));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

#[derive(Debug, Clone)]
struct CachedProfileList {
    scanned_at: std::time::Instant,
    dir_stamp: Option<DirStamp>,
    epoch: u64,
    summaries: Arc<Vec<ProfileSummary>>,
    files: Arc<Vec<(String, Option<DiskStamp>)>>,
    json_bytes: Bytes,
}

/// Thread-safe `.brf` profile loader, validator, upload store, and partitioned compiled-profile cache.
#[derive(Debug)]
pub struct ProfileStore {
    lookups: Arc<LookupMetadata>,
    profiles_dir: PathBuf,
    custom_dir: Option<PathBuf>,
    shared_dir: Option<PathBuf>,
    /// In-memory custom profiles fallback `(generation, source)` when no `custom_dir` is configured.
    memory_custom: Mutex<FastLru<String, (u64, String)>>,
    /// Partitioned read-mostly cache for base profiles (zero overrides) and known-param metadata.
    base_cache: RwLock<BaseCache>,
    /// Bounded O(1) LRU cache strictly for parameterized `profile:*` override compilations.
    override_cache: Mutex<OverrideCache>,
    /// Per-(key, source_version) singleflight table deduplicating concurrent cold compilations.
    in_flight: Mutex<HashMap<FlightKey, Arc<CompileFlight>>>,
    /// Cached `/api/profiles` listing and pre-serialized JSON response.
    list_cache: RwLock<Option<CachedProfileList>>,
    list_epoch: AtomicU64,
    access_tick: AtomicU64,
    /// Serializes uploads and remembers how many profiles the directory holds, because walking
    /// a mounted bucket for every upload is slow.
    disk_upload_lock: Mutex<Option<(Instant, usize)>>,
    max_disk_custom_profiles: usize,
    upload_seq: AtomicU64,
}

impl ProfileStore {
    pub fn new(
        lookups_path: &Path,
        profiles_dir: impl Into<PathBuf>,
        custom_dir: Option<PathBuf>,
        shared_dir: Option<PathBuf>,
    ) -> Result<Self, ProfileStoreError> {
        let lookups = Arc::new(LookupMetadata::from_file(lookups_path)?);
        if let Some(dir) = &custom_dir {
            fs::create_dir_all(dir)?;
        }
        Ok(Self {
            lookups,
            profiles_dir: profiles_dir.into(),
            custom_dir,
            shared_dir,
            memory_custom: Mutex::new(FastLru::new(MAX_MEMORY_CUSTOM_PROFILES)),
            base_cache: RwLock::new(BaseCache::default()),
            override_cache: Mutex::new(OverrideCache::new(MAX_OVERRIDE_CACHE_ENTRIES)),
            in_flight: Mutex::new(HashMap::new()),
            list_cache: RwLock::new(None),
            list_epoch: AtomicU64::new(0),
            access_tick: AtomicU64::new(1),
            disk_upload_lock: Mutex::new(None),
            max_disk_custom_profiles: MAX_DISK_CUSTOM_PROFILES,
            upload_seq: AtomicU64::new(1),
        })
    }

    /// Invalidates the cached `/api/profiles` directory listing.
    pub fn invalidate_list_cache(&self) {
        self.list_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.list_cache.write() {
            *guard = None;
        }
    }

    /// Validates that a profile identifier contains no path separators, traversal,
    /// leading dots, or empty post-prefix stems.
    fn validate_id(name: &str) -> Result<&str, ProfileStoreError> {
        let trimmed = name.strip_suffix(".brf").unwrap_or(name);
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.starts_with('.')
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(ProfileStoreError::InvalidName(name.to_owned()));
        }
        if let Some(stem) = trimmed
            .strip_prefix(CUSTOM_PREFIX)
            .or_else(|| trimmed.strip_prefix(SHARED_PREFIX))
            && (stem.is_empty() || stem.starts_with('.'))
        {
            return Err(ProfileStoreError::InvalidName(name.to_owned()));
        }
        Ok(trimmed)
    }

    fn candidate_disk_path(&self, clean: &str) -> Option<PathBuf> {
        let (dir, stem) = if let Some(id) = clean.strip_prefix(CUSTOM_PREFIX) {
            (self.custom_dir.as_deref()?, id)
        } else if let Some(id) = clean.strip_prefix(SHARED_PREFIX) {
            (self.shared_dir.as_deref()?, id)
        } else {
            (self.profiles_dir.as_path(), clean)
        };
        Some(dir.join(format!("{stem}.brf")))
    }

    /// Combines path existence check and symlink rejection into a single `fs::symlink_metadata`
    /// (`lstat`) syscall. Rejects both live and dangling symlinks as well as non-regular files.
    fn stat_disk_profile(
        &self,
        clean: &str,
    ) -> Result<Option<(PathBuf, DiskStamp)>, ProfileStoreError> {
        let Some(path) = self.candidate_disk_path(clean) else {
            return Ok(None);
        };
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(ProfileStoreError::InvalidName(clean.to_owned()));
                }
                Ok(Some((path, DiskStamp::from_meta(&meta))))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ProfileStoreError::Io(e)),
        }
    }

    /// Reads a disk profile from an already-`lstat`-verified path and verifies via `fstat`
    /// that the opened descriptor matches the expected regular file (defending against
    /// symlink TOCTOU swaps between `lstat` and `open`).
    fn read_disk_profile_checked(
        path: &Path,
        clean: &str,
        expected: &DiskStamp,
    ) -> Result<(String, DiskStamp), ProfileStoreError> {
        let mut expected_stamp = expected.clone();
        for attempt in 0..2 {
            let file = match File::open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ProfileStoreError::NotFound(clean.to_owned()));
                }
                Err(e) => return Err(e.into()),
            };
            let meta = file.metadata()?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ProfileStoreError::InvalidName(clean.to_owned()));
            }
            if meta.len() > MAX_PROFILE_BYTES as u64 {
                return Err(ProfileStoreError::TooLarge);
            }
            let actual_stamp = DiskStamp::from_meta(&meta);

            #[cfg(unix)]
            let identity_matches =
                actual_stamp.dev == expected_stamp.dev && actual_stamp.ino == expected_stamp.ino;
            #[cfg(not(unix))]
            let identity_matches = actual_stamp == expected_stamp;

            if !identity_matches {
                // File was swapped between lstat and open: re-check lstat to reject symlinks.
                let lmeta = fs::symlink_metadata(path)?;
                if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
                    return Err(ProfileStoreError::InvalidName(clean.to_owned()));
                }
                let fresh = DiskStamp::from_meta(&lmeta);
                #[cfg(unix)]
                let still_matches = actual_stamp.dev == fresh.dev && actual_stamp.ino == fresh.ino;
                #[cfg(not(unix))]
                let still_matches = actual_stamp == fresh;

                if !still_matches {
                    if attempt == 0 {
                        expected_stamp = fresh;
                        continue;
                    }
                    return Err(ProfileStoreError::InvalidName(clean.to_owned()));
                }
            }

            let mut src =
                String::with_capacity(actual_stamp.len.min(MAX_PROFILE_BYTES as u64) as usize);
            let mut limited = (&file).take(MAX_PROFILE_BYTES as u64 + 1);
            limited.read_to_string(&mut src)?;
            if src.len() > MAX_PROFILE_BYTES {
                return Err(ProfileStoreError::TooLarge);
            }
            return Ok((src, actual_stamp));
        }
        Err(ProfileStoreError::InvalidName(clean.to_owned()))
    }

    fn validate_override_values(
        profile: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<(), ProfileStoreError> {
        for (k, v) in overrides {
            if v == "true" || v == "false" {
                continue;
            }
            let num: f32 = v.parse().map_err(|_| {
                ProfileStoreError::Compile(ExprError::Parse {
                    profile: profile.to_owned(),
                    line: 0,
                    message: format!("invalid override value '{v}' for '{k}'"),
                })
            })?;
            if !num.is_finite() {
                return Err(ProfileStoreError::Compile(ExprError::Parse {
                    profile: profile.to_owned(),
                    line: 0,
                    message: format!("non-finite override value '{v}' for '{k}'"),
                }));
            }
        }
        Ok(())
    }

    fn lookup_memory_custom<T>(&self, clean: &str, f: impl FnOnce(u64, &str) -> T) -> Option<T> {
        if !clean.starts_with(CUSTOM_PREFIX) {
            return None;
        }
        let mut guard = self.memory_custom.lock().ok()?;
        guard.get_lru(clean).map(|(gen_id, src)| f(*gen_id, src))
    }

    fn current_source_info(
        &self,
        clean: &str,
    ) -> Result<Option<(Option<PathBuf>, SourceVersion)>, ProfileStoreError> {
        if let Some((path, stamp)) = self.stat_disk_profile(clean)? {
            return Ok(Some((Some(path), SourceVersion::Disk(stamp))));
        }
        Ok(self.lookup_memory_custom(clean, |gen_id, _| (None, SourceVersion::Memory(gen_id))))
    }

    fn current_source_version(
        &self,
        clean: &str,
    ) -> Result<Option<SourceVersion>, ProfileStoreError> {
        Ok(self.current_source_info(clean)?.map(|(_, ver)| ver))
    }

    fn read_source_for_info(
        &self,
        clean: &str,
        disk_path: Option<&Path>,
        expected_ver: &SourceVersion,
    ) -> Result<(String, SourceVersion), ProfileStoreError> {
        match (disk_path, expected_ver) {
            (Some(path), SourceVersion::Disk(stamp)) => {
                let (src, actual_stamp) = Self::read_disk_profile_checked(path, clean, stamp)?;
                Ok((src, SourceVersion::Disk(actual_stamp)))
            }
            _ => self
                .lookup_memory_custom(clean, |gen_id, src| {
                    (src.to_owned(), SourceVersion::Memory(gen_id))
                })
                .ok_or_else(|| ProfileStoreError::NotFound(clean.to_owned())),
        }
    }

    /// Reads the raw `.brf` source text for a profile (used by the Leptos profile editor).
    pub fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
        let clean = Self::validate_id(name)?;
        let Some((disk_path, ver)) = self.current_source_info(clean)? else {
            return Err(ProfileStoreError::NotFound(clean.to_owned()));
        };
        let (src, _) = self.read_source_for_info(clean, disk_path.as_deref(), &ver)?;
        Ok(src)
    }

    fn insert_base_entry(
        &self,
        clean: &str,
        version: SourceVersion,
        profile: Arc<CompiledProfile>,
    ) {
        let tick = self.access_tick.fetch_add(1, Ordering::Relaxed);
        let entry = BaseCacheEntry::new(version, profile, tick);
        let Ok(mut guard) = self.base_cache.write() else {
            return;
        };
        guard.insert(clean, entry);
    }

    /// Singleflight helper: either joins an in-flight compilation for `(key, version)` or
    /// runs `compile_fn` once as leader and broadcasts the compiled `Arc<CompiledProfile>`.
    fn singleflight_compile<F>(
        &self,
        key: CacheKey,
        version: SourceVersion,
        compile_fn: F,
    ) -> Result<(Arc<CompiledProfile>, SourceVersion), ProfileStoreError>
    where
        F: FnOnce() -> Result<(Arc<CompiledProfile>, SourceVersion), ProfileStoreError>,
    {
        let flight_key = (key, version);
        let (flight, is_leader) = {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = map.get(&flight_key) {
                (Arc::clone(existing), false)
            } else {
                let f = Arc::new(CompileFlight::new());
                map.insert(flight_key.clone(), Arc::clone(&f));
                (f, true)
            }
        };

        if !is_leader {
            if let FlightOutcome::Ok(profile, version) = flight.wait() {
                return Ok((profile, version));
            }
            // Leader errored or panicked; execute once directly to surface exact typed error.
            return compile_fn();
        }

        let guard = FlightGuard {
            in_flight: &self.in_flight,
            key: flight_key,
            flight,
            finished: false,
        };
        match compile_fn() {
            Ok((profile, version)) => {
                guard.finish(FlightOutcome::Ok(Arc::clone(&profile), version.clone()));
                Ok((profile, version))
            }
            Err(e) => {
                guard.finish(FlightOutcome::Failed);
                Err(e)
            }
        }
    }

    fn get_or_compile_base(
        &self,
        clean: &str,
        disk_path: Option<&Path>,
        current_ver: &SourceVersion,
    ) -> Result<BaseCompiled, ProfileStoreError> {
        if let Ok(guard) = self.base_cache.read()
            && let Some(entry) = guard.entries.get(clean)
            && &entry.version == current_ver
        {
            let tick = self.access_tick.fetch_add(1, Ordering::Relaxed);
            entry.last_used.store(tick, Ordering::Relaxed);
            return Ok((
                Arc::clone(&entry.profile),
                Arc::clone(&entry.known_override_keys),
                entry.version.clone(),
            ));
        }

        let base_key = CacheKey {
            name: clean.to_owned(),
            overrides: Vec::new(),
        };
        let (compiled, version) =
            self.singleflight_compile(base_key, current_ver.clone(), || {
                // Re-check cache in case another thread finished just before we entered singleflight
                if let Ok(guard) = self.base_cache.read()
                    && let Some(entry) = guard.entries.get(clean)
                    && &entry.version == current_ver
                {
                    return Ok((Arc::clone(&entry.profile), entry.version.clone()));
                }
                let (src, version) = self.read_source_for_info(clean, disk_path, current_ver)?;
                let empty = HashMap::new();
                let compiled = Arc::new(CompiledProfile::compile(
                    clean,
                    &src,
                    Arc::clone(&self.lookups),
                    &empty,
                    false,
                )?);
                if let Ok(Some(latest_ver)) = self.current_source_version(clean)
                    && latest_ver == version
                {
                    self.insert_base_entry(clean, version.clone(), Arc::clone(&compiled));
                }
                Ok((compiled, version))
            })?;

        if let Ok(guard) = self.base_cache.read()
            && let Some(entry) = guard.entries.get(clean)
            && Arc::ptr_eq(&entry.profile, &compiled)
            && entry.version == version
        {
            return Ok((
                Arc::clone(&entry.profile),
                Arc::clone(&entry.known_override_keys),
                entry.version.clone(),
            ));
        }

        let known = Arc::new(collect_known_override_keys(&compiled));
        Ok((compiled, known, version))
    }

    fn get_or_compile_override(
        &self,
        clean: &str,
        disk_path: Option<&Path>,
        current_ver: &SourceVersion,
        key: CacheKey,
    ) -> Result<(Arc<CompiledProfile>, SourceVersion), ProfileStoreError> {
        if let Ok(mut guard) = self.override_cache.lock()
            && let Some(entry) = guard.get_lru(&key)
            && &entry.version == current_ver
        {
            return Ok((Arc::clone(&entry.profile), entry.version.clone()));
        }

        self.singleflight_compile(key.clone(), current_ver.clone(), || {
            if let Ok(mut guard) = self.override_cache.lock()
                && let Some(entry) = guard.get_lru(&key)
                && &entry.version == current_ver
            {
                return Ok((Arc::clone(&entry.profile), entry.version.clone()));
            }
            let (src, version) = self.read_source_for_info(clean, disk_path, current_ver)?;
            let filtered_map: HashMap<String, String> = key.overrides.iter().cloned().collect();
            let compiled = Arc::new(CompiledProfile::compile(
                clean,
                &src,
                Arc::clone(&self.lookups),
                &filtered_map,
                false,
            )?);

            let bytes = compiled.memory_bytes();
            // Only populate cache if the source version has not advanced during compilation
            if let Ok(Some(latest_ver)) = self.current_source_version(clean)
                && latest_ver == version
                && let Ok(mut guard) = self.override_cache.lock()
            {
                guard.insert(
                    key.clone(),
                    CacheEntry {
                        version: version.clone(),
                        profile: Arc::clone(&compiled),
                        bytes,
                    },
                );
            }
            Ok((compiled, version))
        })
    }

    /// Loads or retrieves a cached [`CompiledProfile`] for `name` and parameter overrides.
    pub fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
        self.get_compiled_with_version(name, overrides)
            .map(|(profile, _)| profile)
    }

    /// Loads or retrieves a cached [`CompiledProfile`] and the exact source snapshot it came from.
    fn get_compiled_with_version(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<(Arc<CompiledProfile>, SourceVersion), ProfileStoreError> {
        let clean = Self::validate_id(name)?;
        let Some((disk_path, current_ver)) = self.current_source_info(clean)? else {
            return Err(ProfileStoreError::NotFound(clean.to_owned()));
        };

        if overrides.is_empty() {
            return self
                .get_or_compile_base(clean, disk_path.as_deref(), &current_ver)
                .map(|(profile, _, version)| (profile, version));
        }

        // Always resolve/cache the base profile first (shared RwLock read on hit, singleflight on miss).
        match self.get_or_compile_base(clean, disk_path.as_deref(), &current_ver) {
            Ok((base_profile, known_keys, base_version)) => {
                Self::validate_override_values(clean, overrides)?;
                // Filter out unknown `profile:*` keys using cached base profile metadata so
                // arbitrary query params cannot thrash the override LRU or trigger compiles.
                let mut filtered_sorted: Vec<(String, String)> = overrides
                    .iter()
                    .filter(|(k, _)| known_keys.contains(k.as_str()) || is_engine_variable(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if filtered_sorted.is_empty() {
                    return Ok((base_profile, base_version));
                }
                filtered_sorted.sort();
                let key = CacheKey {
                    name: clean.to_owned(),
                    overrides: filtered_sorted,
                };
                self.get_or_compile_override(clean, disk_path.as_deref(), &current_ver, key)
            }
            Err(base_err) => {
                // Legacy compatibility: a profile may reference a variable supplied only by
                // an override (and therefore not compile standalone with empty overrides).
                // Fall back to compiling directly with all supplied overrides.
                let mut sorted_all: Vec<(String, String)> = overrides
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                sorted_all.sort();
                let key = CacheKey {
                    name: clean.to_owned(),
                    overrides: sorted_all,
                };
                match self.get_or_compile_override(clean, disk_path.as_deref(), &current_ver, key) {
                    Ok(out) => Ok(out),
                    Err(e) => Err(match e {
                        ProfileStoreError::Compile(_) => e,
                        _ => base_err,
                    }),
                }
            }
        }
    }

    /// Names an upload after its content, so that servers sharing one directory never hand out the
    /// same ID for different profiles, and applying a profile again does not store another copy.
    fn content_id(source: &str) -> String {
        let hash = Sha256::digest(source.as_bytes());
        let hex: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("{CUSTOM_PREFIX}{hex}")
    }

    /// Validates and stores an uploaded custom `.brf` profile (matching `ProfileUploadHandler`).
    pub fn upload_custom(
        &self,
        requested_id: Option<&str>,
        body: &str,
    ) -> Result<String, ProfileStoreError> {
        self.upload_custom_with_hook(requested_id, body, || Ok(()))
            .map(|(id, _)| id)
    }

    /// Validates and stores a custom profile, calling `before_commit` once the upload is ready
    /// to publish: after compiling, waiting for other uploads, and syncing the temporary file.
    /// Returns the saved ID and the metadata of the exact committed compilation.
    pub fn upload_custom_with_hook(
        &self,
        requested_id: Option<&str>,
        body: &str,
        before_commit: impl FnOnce() -> Result<(), ProfileStoreError>,
    ) -> Result<(String, ProfileSummary), ProfileStoreError> {
        if body.len() > MAX_PROFILE_BYTES {
            return Err(ProfileStoreError::TooLarge);
        }

        let seq = self.upload_seq.fetch_add(1, Ordering::Relaxed);
        let full_id = match requested_id {
            Some(id) => {
                let clean = Self::validate_id(id)?;
                let candidate = if clean.starts_with(CUSTOM_PREFIX) {
                    clean.to_owned()
                } else {
                    format!("{CUSTOM_PREFIX}{clean}")
                };
                // Validate the final prefixed ID length & characters before committing
                Self::validate_id(&candidate)?.to_owned()
            }
            None => Self::content_id(body),
        };

        // Compile to validate syntax & lookup references before storing
        let empty = HashMap::new();
        let compiled = Arc::new(CompiledProfile::compile(
            &full_id,
            body,
            Arc::clone(&self.lookups),
            &empty,
            false,
        )?);
        let summary = Self::summary_from_compiled(&full_id, &compiled);

        let raw_id = full_id.strip_prefix(CUSTOM_PREFIX).unwrap_or(&full_id);
        if let Some(dir) = &self.custom_dir {
            let mut disk_count = self
                .disk_upload_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let final_path = dir.join(format!("{raw_id}.brf"));
            let is_existing = match fs::symlink_metadata(&final_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(ProfileStoreError::InvalidName(full_id.clone()));
                    }
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if !is_existing {
                let known = disk_count
                    .filter(|(at, _)| at.elapsed() < DISK_PROFILE_COUNT_TTL)
                    .filter(|&(_, count)| count < self.max_disk_custom_profiles);
                // Recount before refusing: expired profiles may have been deleted meanwhile.
                if known.is_none() {
                    *disk_count = Some((Instant::now(), count_profile_files(dir)?));
                }
                if disk_count.is_some_and(|(_, count)| count >= self.max_disk_custom_profiles) {
                    return Err(ProfileStoreError::LimitReached);
                }
            }
            // Exclusive sibling temporary file + atomic rename across processes
            let pid = std::process::id();
            let ts_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let tmp_path = dir.join(format!(".{raw_id}.{pid}.{ts_ns}.{seq}.tmp"));
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            let mut guard = TempFileGuard::new(tmp_path.clone());
            tmp_file
                .write_all(body.as_bytes())
                .and_then(|()| tmp_file.sync_all())?;
            let tmp_meta = tmp_file.metadata()?;
            let tmp_stamp = DiskStamp::from_meta(&tmp_meta);
            drop(tmp_file);
            // Everything slow is done; a refused commit only leaves the temp file to clean up.
            before_commit()?;
            fs::rename(&tmp_path, &final_path)?;
            guard.disarm();
            if !is_existing && let Some((_, count)) = disk_count.as_mut() {
                *count += 1;
            }

            // Update caches while still holding `disk_upload_lock` so concurrent overwrites
            // to the same custom ID always commit disk and cache in identical order.
            if let Ok(mut ov_guard) = self.override_cache.lock() {
                ov_guard.retain_by_name(&full_id);
            }
            self.insert_base_entry(&full_id, SourceVersion::Disk(tmp_stamp), compiled);
            self.invalidate_list_cache();
        } else {
            before_commit()?;
            let gen_id = seq;
            if let Ok(mut guard) = self.memory_custom.lock() {
                guard.insert(full_id.clone(), (gen_id, body.to_owned()));
            }
            if let Ok(mut ov_guard) = self.override_cache.lock() {
                ov_guard.retain_by_name(&full_id);
            }
            self.insert_base_entry(&full_id, SourceVersion::Memory(gen_id), compiled);
            self.invalidate_list_cache();
        }

        Ok((full_id, summary))
    }

    fn cached_profile_files_match(&self, files: &[(String, Option<DiskStamp>)]) -> bool {
        for (stem, expected) in files {
            let Some(expected) = expected else {
                return false;
            };
            let path = self.profiles_dir.join(format!("{stem}.brf"));
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.file_type().is_symlink()
                || !meta.file_type().is_file()
                || DiskStamp::from_meta(&meta) != *expected
            {
                return false;
            }
        }
        true
    }

    fn get_or_refresh_profile_list(&self) -> Result<CachedProfileList, ProfileStoreError> {
        let epoch = self.list_epoch.load(Ordering::Acquire);
        let dir_stamp = DirStamp::from_path(&self.profiles_dir);
        let cached_hit = self.list_cache.read().ok().and_then(|guard| {
            guard
                .as_ref()
                // Directory stamps alone can miss additions on mounted filesystems.
                .filter(|cached| {
                    cached.epoch == epoch
                        && cached.scanned_at.elapsed().as_secs() < 30
                        && cached.dir_stamp == dir_stamp
                })
                .cloned()
        });
        if let Some(cached) = cached_hit
            && self.cached_profile_files_match(&cached.files)
        {
            return Ok(cached);
        }

        let mut entries: Vec<(String, Option<DiskStamp>)> = Vec::new();
        for entry in fs::read_dir(&self.profiles_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("brf")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !matches!(stem, "all" | "dummy" | "softaccess")
            {
                let stamp = fs::symlink_metadata(&path)
                    .ok()
                    .map(|meta| DiskStamp::from_meta(&meta));
                entries.push((stem.to_owned(), stamp));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let files = Arc::new(entries);
        let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();

        let empty = HashMap::new();
        let mut summaries = Vec::with_capacity(names.len());
        for name in names {
            if let Ok(profile) = self.get_compiled(name, &empty) {
                summaries.push(Self::summary_from_compiled(name, &profile));
            }
        }
        let json_vec = serde_json::to_vec(&summaries).map_err(std::io::Error::other)?;
        let snapshot = CachedProfileList {
            scanned_at: std::time::Instant::now(),
            dir_stamp: dir_stamp.clone(),
            epoch,
            summaries: Arc::new(summaries),
            files,
            json_bytes: Bytes::from(json_vec),
        };

        let post_epoch = self.list_epoch.load(Ordering::Acquire);
        let post_stamp = DirStamp::from_path(&self.profiles_dir);
        if post_epoch == epoch
            && post_stamp == dir_stamp
            && let Ok(mut guard) = self.list_cache.write()
        {
            *guard = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    /// Fast cache-only lookup returning pre-serialized JSON for `GET /api/profiles` if the
    /// directory/file metadata stamps and invalidation epoch still match (never runs
    /// `read_dir`, but validates each `.brf` file stamp so in-place edits invalidate).
    pub fn try_cached_profiles_json(&self) -> Option<Bytes> {
        let epoch = self.list_epoch.load(Ordering::Acquire);
        let dir_stamp = DirStamp::from_path(&self.profiles_dir);
        let cached = {
            let guard = self.list_cache.read().ok()?;
            guard.as_ref()?.clone()
        };
        if cached.epoch == epoch
            && cached.scanned_at.elapsed().as_secs() < 30
            && cached.dir_stamp == dir_stamp
            && self.cached_profile_files_match(&cached.files)
        {
            return Some(cached.json_bytes);
        }
        None
    }

    /// Returns cached or freshly compiled & serialized JSON bytes for `GET /api/profiles`.
    pub fn list_profiles_json(&self) -> Result<Bytes, ProfileStoreError> {
        Ok(self.get_or_refresh_profile_list()?.json_bytes)
    }

    /// Lists all built-in `.brf` profiles in `profiles_dir` with parsed UI metadata (cached).
    pub fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
        Ok((*self.get_or_refresh_profile_list()?.summaries).clone())
    }

    /// Validates a `.brf` profile source without saving it to disk or memory.
    pub fn validate_source(&self, body: &str) -> Result<ProfileSummary, ProfileStoreError> {
        if body.len() > MAX_PROFILE_BYTES {
            return Err(ProfileStoreError::TooLarge);
        }
        let empty = HashMap::new();
        let compiled =
            CompiledProfile::compile("validation", body, Arc::clone(&self.lookups), &empty, false)?;
        Ok(Self::summary_from_compiled("validation", &compiled))
    }

    fn summary_from_compiled(name: &str, profile: &CompiledProfile) -> ProfileSummary {
        ProfileSummary {
            name: name.to_owned(),
            model: profile
                .model_class
                .clone()
                .unwrap_or_else(|| "StdModel".into()),
            valid_for_bikes: profile.global_bool("validForBikes", false),
            valid_for_cars: profile.global_bool("validForCars", false),
            valid_for_foot: profile.global_bool("validForFoot", false),
            params: profile.declared_params.clone(),
        }
    }
}

impl ProfileRepository for ProfileStore {
    fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
        ProfileStore::list_profiles(self)
    }

    fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
        ProfileStore::read_source(self, name)
    }

    fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
        ProfileStore::get_compiled(self, name, overrides)
    }

    fn source_version(
        &self,
        name: &str,
    ) -> Result<Option<ProfileSourceVersion>, ProfileStoreError> {
        let clean = ProfileStore::validate_id(name)?;
        Ok(self
            .current_source_version(clean)?
            .map(ProfileSourceVersion::from))
    }

    fn get_compiled_with_version(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<(Arc<CompiledProfile>, Option<ProfileSourceVersion>), ProfileStoreError> {
        ProfileStore::get_compiled_with_version(self, name, overrides)
            .map(|(profile, version)| (profile, Some(ProfileSourceVersion::from(version))))
    }

    fn canonicalize_overrides(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
        expected_version: Option<&ProfileSourceVersion>,
    ) -> Vec<(String, String)> {
        if overrides.is_empty() {
            return Vec::new();
        }
        let sorted_all = || {
            let mut pairs: Vec<(String, String)> = overrides
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            pairs.sort();
            pairs
        };
        let Some(expected_version) = expected_version else {
            return sorted_all();
        };
        let Ok(clean) = ProfileStore::validate_id(name) else {
            return sorted_all();
        };
        // Invalid values must never be filtered out, or a route cache hit would skip validation.
        if ProfileStore::validate_override_values(clean, overrides).is_err() {
            return sorted_all();
        }
        let Ok(guard) = self.base_cache.read() else {
            return sorted_all();
        };
        let Some(entry) = guard.entries.get(clean) else {
            return sorted_all();
        };
        if !entry.version.matches_public(expected_version) {
            return sorted_all();
        }
        let mut filtered: Vec<(String, String)> = overrides
            .iter()
            .filter(|(k, _)| entry.known_override_keys.contains(k.as_str()) || is_engine_variable(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        filtered.sort();
        filtered
    }

    fn validate_source(&self, source: &str) -> Result<ProfileSummary, ProfileStoreError> {
        ProfileStore::validate_source(self, source)
    }

    fn save_custom(
        &self,
        existing_id: Option<&str>,
        source: &str,
        before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
    ) -> Result<(String, ProfileSummary), ProfileStoreError> {
        self.upload_custom_with_hook(existing_id, source, before_commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_BRF: &str = "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n";

    fn fixtures_profiles_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2")
    }

    fn temp_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("{label}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_id_rejects_empty_post_prefix_and_leading_dot() {
        for bad in [
            "",
            ".brf",
            ".hidden",
            ".hidden.brf",
            "custom_",
            "shared_",
            "custom_.brf",
            "shared_.brf",
            "custom_.hidden",
            "shared_.hidden",
            "../evil",
            "a/b",
        ] {
            assert!(
                ProfileStore::validate_id(bad).is_err(),
                "expected validate_id({bad:?}) to fail"
            );
        }
        assert_eq!(ProfileStore::validate_id("trekking").unwrap(), "trekking");
        assert_eq!(
            ProfileStore::validate_id("custom_abc123.brf").unwrap(),
            "custom_abc123"
        );
    }

    #[cfg(unix)]
    #[test]
    fn upload_and_read_reject_symlinks_without_leaking_path() {
        let custom_dir = temp_test_dir("brouter_profile_symlink");
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            Some(custom_dir.clone()),
            None,
        )
        .unwrap();

        let link_path = custom_dir.join("dangling.brf");
        let target = custom_dir.join("does_not_exist.brf");
        std::os::unix::fs::symlink(&target, &link_path).unwrap();
        assert!(!link_path.exists()); // Confirm it is dangling

        let err = store
            .upload_custom(Some("custom_dangling"), MINIMAL_BRF)
            .expect_err("dangling symlink must be rejected on upload");
        let msg = err.to_string();
        assert!(
            !msg.contains(&custom_dir.display().to_string()),
            "error leaked filesystem path: {msg}"
        );

        let read_err = store
            .read_source("custom_dangling")
            .expect_err("dangling symlink must be rejected on read");
        assert!(matches!(read_err, ProfileStoreError::InvalidName(_)));

        let live_link = custom_dir.join("live_link.brf");
        std::os::unix::fs::symlink(profiles_dir.join("trekking.brf"), &live_link).unwrap();
        let live_err = store
            .get_compiled("custom_live_link", &HashMap::new())
            .expect_err("live symlink must be rejected on compile");
        assert!(matches!(live_err, ProfileStoreError::InvalidName(_)));

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn memory_custom_evicts_oldest_instead_of_clearing_all() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
            .unwrap();

        for i in 0..=MAX_MEMORY_CUSTOM_PROFILES {
            store
                .upload_custom(Some(&format!("custom_u{i}")), MINIMAL_BRF)
                .unwrap();
        }

        // Oldest entry evicted, newest & other users retained
        assert!(store.read_source("custom_u0").is_err());
        assert!(store.read_source("custom_u1").is_ok());
        assert!(
            store
                .read_source(&format!("custom_u{MAX_MEMORY_CUSTOM_PROFILES}"))
                .is_ok()
        );
        assert_eq!(
            store.memory_custom.lock().unwrap().len(),
            MAX_MEMORY_CUSTOM_PROFILES
        );
    }

    #[test]
    fn stores_sharing_a_directory_see_each_others_uploads() {
        let custom_dir = temp_test_dir("brouter_profile_shared_dir");
        let open_store = || {
            ProfileStore::new(
                Path::new("../../fixtures/profiles2/lookups.dat"),
                "../../fixtures/profiles2",
                Some(custom_dir.clone()),
                None,
            )
            .unwrap()
        };
        let (a, b) = (open_store(), open_store());
        let changed = format!("{MINIMAL_BRF}\n# changed\n");

        let id = a.upload_custom(None, MINIMAL_BRF).unwrap();
        assert_eq!(b.read_source(&id).unwrap(), MINIMAL_BRF);
        assert!(b.get_compiled(&id, &HashMap::new()).is_ok());

        // The same profile keeps its ID on every server; another profile never reuses it.
        assert_eq!(b.upload_custom(None, MINIMAL_BRF).unwrap(), id);
        assert_ne!(b.upload_custom(None, &changed).unwrap(), id);
        assert_eq!(a.read_source(&id).unwrap(), MINIMAL_BRF);
        assert_eq!(fs::read_dir(&custom_dir).unwrap().count(), 2);

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn disk_custom_profile_cap_blocks_new_but_allows_overwrite() {
        let custom_dir = temp_test_dir("brouter_profile_cap");
        let profiles_dir = fixtures_profiles_dir();
        let mut store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            Some(custom_dir.clone()),
            None,
        )
        .unwrap();
        store.max_disk_custom_profiles = 2;

        store
            .upload_custom(Some("custom_one"), MINIMAL_BRF)
            .unwrap();
        store
            .upload_custom(Some("custom_two"), MINIMAL_BRF)
            .unwrap();

        // Overwrite existing id still succeeds
        store
            .upload_custom(Some("custom_one"), MINIMAL_BRF)
            .unwrap();

        // Creating a third new file is rejected
        let err = store
            .upload_custom(Some("custom_three"), MINIMAL_BRF)
            .expect_err("cap should reject new profile");
        assert!(matches!(err, ProfileStoreError::LimitReached));

        // A deleted profile makes room again, even though the count is remembered.
        fs::remove_file(custom_dir.join("two.brf")).unwrap();
        store
            .upload_custom(Some("custom_three"), MINIMAL_BRF)
            .unwrap();

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn override_thrashing_never_evicts_base_cache_and_filters_unknown_keys() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
            .unwrap();

        let empty = HashMap::new();
        let base_trekking = store.get_compiled("trekking", &empty).unwrap();

        // Unknown profile:* keys return the exact cached base Arc with zero override cache entries
        for i in 0..200 {
            let mut ov = HashMap::new();
            ov.insert(format!("unknown_param_{i}"), "1".to_owned());
            let got = store.get_compiled("trekking", &ov).unwrap();
            assert!(
                Arc::ptr_eq(&base_trekking, &got),
                "unknown override key must reuse cached base profile Arc"
            );
        }
        assert_eq!(store.override_cache.lock().unwrap().lru.len(), 0);

        // The engine knows some variables that the profile does not mention.
        let setting = "correctMisplacedViaPoints";
        let ov = HashMap::from([(setting.to_owned(), "1".to_owned())]);
        let car = store.get_compiled("car-vario", &ov).unwrap();
        assert!(car.global_bool(setting, false));

        // Known override thrashing beyond MAX_OVERRIDE_CACHE_ENTRIES never evicts base profiles
        for i in 0..(MAX_OVERRIDE_CACHE_ENTRIES + 32) {
            let mut ov = HashMap::new();
            ov.insert("avoid_unsafe".to_owned(), format!("{:.3}", i as f32 * 0.01));
            let _ = store.get_compiled("trekking", &ov).unwrap();
        }
        assert_eq!(
            store.override_cache.lock().unwrap().lru.len(),
            MAX_OVERRIDE_CACHE_ENTRIES
        );
        let base_after = store.get_compiled("trekking", &empty).unwrap();
        assert!(
            Arc::ptr_eq(&base_trekking, &base_after),
            "override cache thrashing must never evict base profile cache"
        );
    }

    #[test]
    fn huge_profiles_push_each_other_out_of_the_caches() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
            .unwrap();
        let mut source = "---context:global\nassign speed = 1 # %speed% | x | number\n\
                          ---context:way\nassign costfactor = speed\n"
            .to_owned();
        while source.len() < MAX_PROFILE_BYTES - 100 {
            source += &format!("assign v{:x} = 1\n", source.len());
        }
        source += "---context:node\nassign initialcost = 0\n";
        let trekking = store.get_compiled("trekking", &HashMap::new()).unwrap();
        let taken = |store: &ProfileStore| -> [(usize, usize); 2] {
            let base = store.base_cache.read().unwrap();
            let overrides = store.override_cache.lock().unwrap();
            let base_sum: usize = base.entries.values().map(|e| e.bytes).sum();
            let ov_sum: usize = overrides.lru.values().map(|e| e.bytes).sum();
            assert_eq!(base.used_bytes, base_sum, "base_cache used_bytes drifted");
            assert_eq!(overrides.used_bytes, ov_sum, "override_cache used_bytes drifted");
            [
                (base.entries.len(), base.used_bytes),
                (overrides.lru.len(), overrides.used_bytes),
            ]
        };
        for i in 0..20 {
            let id = store.upload_custom(Some(&format!("custom_h{i}")), &source).unwrap();
            let speed = HashMap::from([("speed".to_owned(), "2".to_owned())]);
            assert!(store.get_compiled(&id, &speed).is_ok());
            for (kept, bytes) in taken(&store) {
                assert!(kept > 0 && bytes <= MAX_COMPILED_BYTES, "{kept} profiles, {bytes} bytes");
            }
        }
        assert!(taken(&store).iter().all(|&(kept, _)| kept < 20), "{:?}", taken(&store));
        let again = store.get_compiled("trekking", &HashMap::new()).unwrap();
        assert!(Arc::ptr_eq(&trekking, &again), "uploads push out a bundled profile");
        assert!(store.get_compiled("custom_h0", &HashMap::new()).is_ok());
    }

    #[test]
    fn profile_list_cache_invalidates_on_in_place_edit_and_add() {
        let profiles_dir = temp_test_dir("brouter_profile_list_cache");
        let lookups = fixtures_profiles_dir().join("lookups.dat");
        let store = ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap();

        let bikes_on = "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n";
        let bikes_off = "---context:global\nassign validForBikes 0\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n# changed\n";
        fs::write(profiles_dir.join("alpha.brf"), bikes_on).unwrap();
        let first = store.list_profiles().unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].valid_for_bikes);

        // In-place overwrite changes the file stamp even when the directory mtime does not.
        fs::write(profiles_dir.join("alpha.brf"), bikes_off).unwrap();
        let second = store.list_profiles().unwrap();
        assert_eq!(second.len(), 1);
        assert!(
            !second[0].valid_for_bikes,
            "cached /api/profiles listing must refresh after an in-place .brf edit"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&store.list_profiles_json().unwrap()).unwrap();
        assert_eq!(json[0]["valid_for_bikes"], false);

        // Simulate an addition on a mount with a stale directory stamp.
        fs::write(profiles_dir.join("beta.brf"), bikes_on).unwrap();
        {
            let mut guard = store.list_cache.write().unwrap();
            let entry = guard.as_mut().unwrap();
            entry.dir_stamp = DirStamp::from_path(&profiles_dir);
            entry.scanned_at -= std::time::Duration::from_secs(31);
        }
        assert!(store.try_cached_profiles_json().is_none());
        let third = store.list_profiles().unwrap();
        assert_eq!(third.len(), 2);
        assert!(third.iter().any(|p| p.name == "beta"));

        let _ = fs::remove_dir_all(&profiles_dir);
    }

    #[test]
    fn disk_profile_read_enforces_size_cap_and_rejects_invalid_overrides() {
        let custom_dir = temp_test_dir("brouter_profile_cap_read");
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            Some(custom_dir.clone()),
            None,
        )
        .unwrap();

        let oversized = vec![b' '; MAX_PROFILE_BYTES + 1];
        fs::write(custom_dir.join("big.brf"), oversized).unwrap();
        let err = store
            .get_compiled("custom_big", &HashMap::new())
            .expect_err("oversized disk profile must be rejected");
        assert!(matches!(err, ProfileStoreError::TooLarge));

        let mut bad_ov = HashMap::new();
        bad_ov.insert("unknown_param".to_owned(), "NaN".to_owned());
        let err = store
            .get_compiled("trekking", &bad_ov)
            .expect_err("non-finite override must be rejected even when key is unknown");
        assert!(matches!(err, ProfileStoreError::Compile(_)));

        let mut good_ov = HashMap::new();
        good_ov.insert("maxSpeed".to_owned(), "37".to_owned());
        let p = store
            .get_compiled("fastbike", &good_ov)
            .expect("engine global override must apply");
        assert!((p.global_var("maxSpeed", 0.0) - 37.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn override_supplied_variable_profile_compiles_via_fallback() {
        let profiles_dir = temp_test_dir("brouter_profile_override_var");
        let lookups = fixtures_profiles_dir().join("lookups.dat");
        let store = ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap();
        let src = "---context:global\n---context:way\nassign costfactor = custom_speed\n---context:node\nassign initialcost 0\n";
        fs::write(profiles_dir.join("gamma.brf"), src).unwrap();

        let mut ov = HashMap::new();
        ov.insert("custom_speed".to_owned(), "2.5".to_owned());
        let p = store
            .get_compiled("gamma", &ov)
            .expect("profile referencing override-supplied var must compile");
        assert!((p.global_var("custom_speed", 0.0) - 2.5).abs() < 1e-6);

        let _ = fs::remove_dir_all(&profiles_dir);
    }

    #[test]
    fn cold_concurrent_compiles_share_singleflight_profile() {
        let profiles_dir = fixtures_profiles_dir();
        let store = Arc::new(
            ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
                .unwrap(),
        );
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let empty = HashMap::new();
                barrier.wait();
                store.get_compiled("trekking", &empty).unwrap()
            }));
        }
        let profiles: Vec<Arc<CompiledProfile>> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        for p in &profiles[1..] {
            assert!(
                Arc::ptr_eq(&profiles[0], p),
                "concurrent cold compiles must share one singleflight Arc"
            );
        }
    }

    #[test]
    fn upload_asks_to_commit_only_once_ready_to_publish() {
        let dir = temp_test_dir("brouter_commit_hook");
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            Some(dir.clone()),
            None,
        )
        .unwrap();
        let files = || -> Vec<PathBuf> {
            fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect()
        };
        let res = store.upload_custom_with_hook(Some("late"), MINIMAL_BRF, || {
            assert!(store.disk_upload_lock.try_lock().is_err());
            let written = files();
            assert_eq!(written.len(), 1, "only the temp file: {written:?}");
            assert_eq!(fs::read_to_string(&written[0]).unwrap(), MINIMAL_BRF);
            Err(ProfileStoreError::Cancelled)
        });
        assert!(
            matches!(res, Err(ProfileStoreError::Cancelled)),
            "got {res:?}"
        );
        assert!(files().is_empty(), "a refused commit must leave nothing");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn custom_upload_invalidates_stale_override_and_updates_base() {
        let custom_dir = temp_test_dir("brouter_profile_inval");
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            Some(custom_dir.clone()),
            None,
        )
        .unwrap();

        let v1 = "---context:global\nassign validForBikes 1\nassign speed_bias 1.0\n---context:way\nassign costfactor multiply 1.0 speed_bias\n---context:node\nassign initialcost 0\n";
        let v2 = "---context:global\nassign validForBikes 1\nassign speed_bias 5.0\n---context:way\nassign costfactor multiply 2.0 speed_bias\n---context:node\nassign initialcost 0\n";

        store.upload_custom(Some("custom_dyn"), v1).unwrap();
        let mut ov = HashMap::new();
        ov.insert("speed_bias".to_owned(), "3.0".to_owned());
        let p1 = store.get_compiled("custom_dyn", &ov).unwrap();
        assert!((p1.global_var("speed_bias", 0.0) - 3.0).abs() < 1e-6);

        // Overwrite with v2: stale override variant must be invalidated and base updated
        store.upload_custom(Some("custom_dyn"), v2).unwrap();
        let base_v2 = store.get_compiled("custom_dyn", &HashMap::new()).unwrap();
        assert_eq!(base_v2.global_var("speed_bias", 0.0), 5.0);
        let p2 = store.get_compiled("custom_dyn", &ov).unwrap();
        assert!(!Arc::ptr_eq(&p1, &p2));

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn oversized_entry_does_not_evict_existing_cache_entries() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
            .unwrap();
        let empty = HashMap::new();
        let trekking = store.get_compiled("trekking", &empty).unwrap();
        let ov = HashMap::from([("avoid_unsafe".to_owned(), "0.5".to_owned())]);
        let trekking_ov = store.get_compiled("trekking", &ov).unwrap();

        let base_before = store.base_cache.read().unwrap().used_bytes;
        let ov_before = store.override_cache.lock().unwrap().used_bytes;
        assert!(base_before > 0);
        assert!(ov_before > 0);

        // Insert a synthetic oversized entry into base_cache via a temporary huge bytes value.
        let tick = store.access_tick.fetch_add(1, Ordering::Relaxed);
        let huge_base = BaseCacheEntry {
            version: SourceVersion::Memory(1),
            profile: Arc::clone(&trekking),
            known_override_keys: Arc::new(HashSet::new()),
            bytes: MAX_COMPILED_BYTES + 1,
            last_used: AtomicU64::new(tick),
        };
        {
            let mut guard = store.base_cache.write().unwrap();
            guard.insert("custom_huge", huge_base);
        }
        assert!(store.base_cache.read().unwrap().entries.contains_key("trekking"));
        assert_eq!(store.base_cache.read().unwrap().used_bytes, base_before);

        // Insert an oversized entry through OverrideCache::insert directly.
        {
            let mut guard = store.override_cache.lock().unwrap();
            guard.insert(
                CacheKey {
                    name: "custom_huge".to_owned(),
                    overrides: Vec::new(),
                },
                CacheEntry {
                    version: SourceVersion::Memory(1),
                    profile: Arc::clone(&trekking_ov),
                    bytes: MAX_COMPILED_BYTES + 1,
                },
            );
            assert_eq!(guard.lru.len(), 1);
            assert_eq!(guard.used_bytes, ov_before);
        }
    }

    #[test]
    fn canonicalize_overrides_filters_unknown_keys_and_preserves_invalid_values() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(&profiles_dir.join("lookups.dat"), &profiles_dir, None, None)
            .unwrap();
        let _ = store.get_compiled("trekking", &HashMap::new()).unwrap();
        let ver = ProfileRepository::source_version(&store, "trekking")
            .unwrap()
            .unwrap();

        let ov = HashMap::from([
            ("unknown_key_1".to_owned(), "42".to_owned()),
            ("avoid_unsafe".to_owned(), "0.7".to_owned()),
            ("correctMisplacedViaPoints".to_owned(), "1".to_owned()),
        ]);
        let canon = ProfileRepository::canonicalize_overrides(&store, "trekking", &ov, Some(&ver));
        assert_eq!(
            canon,
            vec![
                ("avoid_unsafe".to_owned(), "0.7".to_owned()),
                ("correctMisplacedViaPoints".to_owned(), "1".to_owned()),
            ]
        );

        // Version mismatch must return all sorted pairs unfiltered so a racing upload never
        // drops a valid override or joins the wrong flight.
        let wrong_ver = ProfileSourceVersion::Memory(u64::MAX);
        assert_eq!(
            ProfileRepository::canonicalize_overrides(&store, "trekking", &ov, Some(&wrong_ver)),
            vec![
                ("avoid_unsafe".to_owned(), "0.7".to_owned()),
                ("correctMisplacedViaPoints".to_owned(), "1".to_owned()),
                ("unknown_key_1".to_owned(), "42".to_owned()),
            ]
        );
        assert_eq!(
            ProfileRepository::canonicalize_overrides(&store, "trekking", &ov, None),
            vec![
                ("avoid_unsafe".to_owned(), "0.7".to_owned()),
                ("correctMisplacedViaPoints".to_owned(), "1".to_owned()),
                ("unknown_key_1".to_owned(), "42".to_owned()),
            ]
        );

        let only_unknown = HashMap::from([("unknown_key_1".to_owned(), "42".to_owned())]);
        assert!(
            ProfileRepository::canonicalize_overrides(&store, "trekking", &only_unknown, Some(&ver))
                .is_empty()
        );

        let invalid = HashMap::from([("unknown_key_1".to_owned(), "NaN".to_owned())]);
        assert_eq!(
            ProfileRepository::canonicalize_overrides(&store, "trekking", &invalid, Some(&ver)),
            vec![("unknown_key_1".to_owned(), "NaN".to_owned())]
        );
    }
}

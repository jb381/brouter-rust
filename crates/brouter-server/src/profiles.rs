//! Profile registry, compilation cache, and custom `.brf` upload store
//! matching `ProfileCache` and `ProfileUploadHandler`.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::Hash;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_expressions::{CompiledProfile, LookupMetadata, ProfileParamMeta};
use brouter_mcp::TempFileGuard;
use serde::Serialize;
use thiserror::Error;

pub const CUSTOM_PREFIX: &str = "custom_";
pub const SHARED_PREFIX: &str = "shared_";
const MAX_PROFILE_BYTES: usize = 512 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;
const MAX_MEMORY_CUSTOM_PROFILES: usize = 256;
const MAX_DISK_CUSTOM_PROFILES: usize = 1024;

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceVersion {
    Disk(Option<SystemTime>),
    Memory(u64),
}

#[derive(Debug, Clone)]
struct CacheEntry {
    version: SourceVersion,
    profile: Arc<CompiledProfile>,
}

#[derive(Debug)]
struct BoundedMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    max_len: usize,
}

impl<K: Eq + Hash + Clone, V> BoundedMap<K, V> {
    fn new(max_len: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            max_len,
        }
    }

    fn get_lru<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if !self.map.contains_key(key) {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|k| k.borrow() == key)
            && pos + 1 != self.order.len()
            && let Some(k) = self.order.remove(pos)
        {
            self.order.push_back(k);
        }
        self.map.get(key)
    }

    fn retain(&mut self, mut f: impl FnMut(&K, &mut V) -> bool) {
        self.map.retain(&mut f);
        self.order.retain(|k| self.map.contains_key(k));
    }

    fn insert(&mut self, key: K, value: V) {
        if self.max_len == 0 {
            return;
        }
        if self.map.contains_key(&key) {
            self.map.insert(key.clone(), value);
            if let Some(pos) = self.order.iter().position(|k| k == &key)
                && pos + 1 != self.order.len()
                && let Some(k) = self.order.remove(pos)
            {
                self.order.push_back(k);
            }
            return;
        }
        while self.map.len() >= self.max_len {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

/// Thread-safe `.brf` profile loader, validator, upload store, and compiled-profile cache.
#[derive(Debug)]
pub struct ProfileStore {
    lookups: Arc<LookupMetadata>,
    profiles_dir: PathBuf,
    custom_dir: Option<PathBuf>,
    shared_dir: Option<PathBuf>,
    /// In-memory custom profiles fallback `(generation, source)` when no `custom_dir` is configured.
    memory_custom: Mutex<BoundedMap<String, (u64, String)>>,
    cache: Mutex<BoundedMap<CacheKey, CacheEntry>>,
    disk_upload_lock: Mutex<()>,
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
            memory_custom: Mutex::new(BoundedMap::new(MAX_MEMORY_CUSTOM_PROFILES)),
            cache: Mutex::new(BoundedMap::new(MAX_CACHE_ENTRIES)),
            disk_upload_lock: Mutex::new(()),
            max_disk_custom_profiles: MAX_DISK_CUSTOM_PROFILES,
            upload_seq: AtomicU64::new(1),
        })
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

    fn reject_symlink(path: &Path, label: &str) -> Result<Option<SystemTime>, ProfileStoreError> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(ProfileStoreError::InvalidName(label.to_owned()));
        }
        Ok(meta.modified().ok())
    }

    fn resolve_path(&self, clean: &str) -> Option<PathBuf> {
        let (dir, stem) = if let Some(id) = clean.strip_prefix(CUSTOM_PREFIX) {
            (self.custom_dir.as_deref()?, id)
        } else if let Some(id) = clean.strip_prefix(SHARED_PREFIX) {
            (self.shared_dir.as_deref()?, id)
        } else {
            (self.profiles_dir.as_path(), clean)
        };
        let path = dir.join(format!("{stem}.brf"));
        path.exists().then_some(path)
    }

    fn lookup_memory_custom<T>(&self, clean: &str, f: impl FnOnce(u64, &str) -> T) -> Option<T> {
        if !clean.starts_with(CUSTOM_PREFIX) {
            return None;
        }
        let mut guard = self.memory_custom.lock().ok()?;
        guard.get_lru(clean).map(|(gen_id, src)| f(*gen_id, src))
    }

    fn resolve_source(&self, name: &str) -> Result<(String, SourceVersion), ProfileStoreError> {
        let clean = Self::validate_id(name)?;
        if let Some(path) = self.resolve_path(clean) {
            let mtime = Self::reject_symlink(&path, clean)?;
            return Ok((fs::read_to_string(path)?, SourceVersion::Disk(mtime)));
        }
        self.lookup_memory_custom(clean, |gen_id, src| {
            (src.to_owned(), SourceVersion::Memory(gen_id))
        })
        .ok_or_else(|| ProfileStoreError::NotFound(clean.to_owned()))
    }

    fn current_source_version(&self, clean: &str) -> Result<Option<SourceVersion>, ProfileStoreError> {
        if let Some(path) = self.resolve_path(clean) {
            return Ok(Some(SourceVersion::Disk(Self::reject_symlink(&path, clean)?)));
        }
        Ok(self.lookup_memory_custom(clean, |gen_id, _| SourceVersion::Memory(gen_id)))
    }

    /// Reads the raw `.brf` source text for a profile (used by the Leptos profile editor).
    pub fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
        self.resolve_source(name).map(|(src, _)| src)
    }

    /// Loads or retrieves a cached [`CompiledProfile`] for `name` and parameter overrides.
    pub fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
        let clean = Self::validate_id(name)?.to_owned();
        let mut sorted_ov: Vec<(String, String)> = overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sorted_ov.sort();
        let key = CacheKey {
            name: clean.clone(),
            overrides: sorted_ov,
        };

        // Fast stat/generation cache check before reading full source
        if let Some(current_ver) = self.current_source_version(&clean)?
            && let Ok(mut guard) = self.cache.lock()
            && let Some(entry) = guard.get_lru(&key)
            && entry.version == current_ver
        {
            return Ok(Arc::clone(&entry.profile));
        }

        let (src, version) = self.resolve_source(&clean)?;
        let compiled = Arc::new(CompiledProfile::compile(
            &clean,
            &src,
            Arc::clone(&self.lookups),
            overrides,
            false,
        )?);

        // Only populate cache if the source version has not advanced during compilation
        if let Ok(Some(latest_ver)) = self.current_source_version(&clean)
            && latest_ver == version
            && let Ok(mut guard) = self.cache.lock()
        {
            guard.insert(
                key,
                CacheEntry {
                    version,
                    profile: Arc::clone(&compiled),
                },
            );
        }

        Ok(compiled)
    }

    /// Validates and stores an uploaded custom `.brf` profile (matching `ProfileUploadHandler`).
    pub fn upload_custom(
        &self,
        requested_id: Option<&str>,
        body: &str,
    ) -> Result<String, ProfileStoreError> {
        self.upload_custom_with_summary(requested_id, body)
            .map(|(id, _)| id)
    }

    /// Validates, stores, and returns both the saved custom profile ID and metadata from the
    /// exact committed compilation.
    pub fn upload_custom_with_summary(
        &self,
        requested_id: Option<&str>,
        body: &str,
    ) -> Result<(String, ProfileSummary), ProfileStoreError> {
        self.upload_custom_inner(requested_id, body, || Ok(()), |e| e)
    }

    fn upload_custom_inner<E, F, M>(
        &self,
        requested_id: Option<&str>,
        body: &str,
        before_commit: F,
        map_err: M,
    ) -> Result<(String, ProfileSummary), E>
    where
        F: FnOnce() -> Result<(), E>,
        M: Fn(ProfileStoreError) -> E,
    {
        if body.len() > MAX_PROFILE_BYTES {
            return Err(map_err(ProfileStoreError::TooLarge));
        }

        let seq = self.upload_seq.fetch_add(1, Ordering::Relaxed);
        let full_id = match requested_id {
            Some(id) => {
                let clean = Self::validate_id(id).map_err(&map_err)?;
                let candidate = if clean.starts_with(CUSTOM_PREFIX) {
                    clean.to_owned()
                } else {
                    format!("{CUSTOM_PREFIX}{clean}")
                };
                // Validate the final prefixed ID length & characters before committing
                Self::validate_id(&candidate).map_err(&map_err)?.to_owned()
            }
            None => {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                format!("{CUSTOM_PREFIX}{ts}_{seq}")
            }
        };

        // Compile to validate syntax & lookup references before storing
        let empty = HashMap::new();
        let compiled = Arc::new(
            CompiledProfile::compile(&full_id, body, Arc::clone(&self.lookups), &empty, false)
                .map_err(|e| map_err(ProfileStoreError::Compile(e)))?,
        );
        let summary = Self::summary_from_compiled(&full_id, &compiled);

        // Allow callers (e.g. MCP cancellation/commit protocol) to abort after compiling
        // and immediately before mutating disk/memory state.
        before_commit()?;

        let raw_id = full_id.strip_prefix(CUSTOM_PREFIX).unwrap_or(&full_id);
        let version = if let Some(dir) = &self.custom_dir {
            let _disk_guard = self
                .disk_upload_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let final_path = dir.join(format!("{raw_id}.brf"));
            let is_existing = match fs::symlink_metadata(&final_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(map_err(ProfileStoreError::InvalidName(full_id.clone())));
                    }
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(map_err(ProfileStoreError::Io(e))),
            };
            if !is_existing {
                let mut count = 0usize;
                for entry in fs::read_dir(dir).map_err(|e| map_err(ProfileStoreError::Io(e)))? {
                    let entry = entry.map_err(|e| map_err(ProfileStoreError::Io(e)))?;
                    let is_regular = entry.file_type().is_ok_and(|ft| ft.is_file());
                    let path = entry.path();
                    if is_regular && path.extension().and_then(|e| e.to_str()) == Some("brf") {
                        count += 1;
                        if count >= self.max_disk_custom_profiles {
                            return Err(map_err(ProfileStoreError::LimitReached));
                        }
                    }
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
                .open(&tmp_path)
                .map_err(|e| map_err(ProfileStoreError::Io(e)))?;
            let mut guard = TempFileGuard::new(tmp_path.clone());
            tmp_file
                .write_all(body.as_bytes())
                .and_then(|()| tmp_file.sync_all())
                .map_err(|e| map_err(ProfileStoreError::Io(e)))?;
            drop(tmp_file);
            let tmp_mtime = fs::metadata(&tmp_path).and_then(|m| m.modified()).ok();
            fs::rename(&tmp_path, &final_path).map_err(|e| map_err(ProfileStoreError::Io(e)))?;
            guard.disarm();
            SourceVersion::Disk(tmp_mtime)
        } else {
            let gen_id = seq;
            if let Ok(mut guard) = self.memory_custom.lock() {
                guard.insert(full_id.clone(), (gen_id, body.to_owned()));
            }
            SourceVersion::Memory(gen_id)
        };

        // Invalidate stale cached variants of this custom profile and seed default
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|k, _| k.name != full_id);
            guard.insert(
                CacheKey {
                    name: full_id.clone(),
                    overrides: Vec::new(),
                },
                CacheEntry {
                    version,
                    profile: compiled,
                },
            );
        }

        Ok((full_id, summary))
    }

    /// Lists all built-in `.brf` profiles in `profiles_dir` with parsed UI metadata.
    pub fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.profiles_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("brf")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    // Exclude internal map-creator helper profiles from UI default list
                    if !matches!(stem, "all" | "dummy" | "softaccess") {
                        names.push(stem.to_owned());
                    }
                }
        }
        names.sort();

        let empty = HashMap::new();
        let mut summaries = Vec::with_capacity(names.len());
        for name in names {
            if let Ok(profile) = self.get_compiled(&name, &empty) {
                summaries.push(Self::summary_from_compiled(&name, &profile));
            }
        }
        Ok(summaries)
    }

    /// Validates a `.brf` profile source without saving it to disk or memory.
    pub fn validate_source(&self, body: &str) -> Result<ProfileSummary, ProfileStoreError> {
        if body.len() > MAX_PROFILE_BYTES {
            return Err(ProfileStoreError::TooLarge);
        }
        let empty = HashMap::new();
        let compiled = CompiledProfile::compile(
            "validation",
            body,
            Arc::clone(&self.lookups),
            &empty,
            false,
        )?;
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

fn map_repo_err(e: ProfileStoreError) -> brouter_mcp::ProfileRepoError {
    match e {
        ProfileStoreError::NotFound(s) => brouter_mcp::ProfileRepoError::NotFound(s),
        ProfileStoreError::InvalidName(s) => brouter_mcp::ProfileRepoError::InvalidName(s),
        ProfileStoreError::TooLarge => {
            brouter_mcp::ProfileRepoError::TooLarge(format!("max {MAX_PROFILE_BYTES} bytes"))
        }
        ProfileStoreError::LimitReached => {
            brouter_mcp::ProfileRepoError::TooLarge(format!(
                "custom profile limit reached (max {MAX_DISK_CUSTOM_PROFILES})"
            ))
        }
        ProfileStoreError::Compile(e) => brouter_mcp::ProfileRepoError::Compile(e.to_string()),
        ProfileStoreError::Io(e) => brouter_mcp::ProfileRepoError::Io(e.to_string()),
    }
}

fn to_mcp_info(summary: ProfileSummary) -> brouter_mcp::ProfileInfo {
    brouter_mcp::ProfileInfo {
        name: summary.name,
        model: summary.model,
        valid_for_bikes: summary.valid_for_bikes,
        valid_for_cars: summary.valid_for_cars,
        valid_for_foot: summary.valid_for_foot,
        params: summary.params.iter().map(Into::into).collect(),
    }
}

impl brouter_mcp::ProfileRepository for ProfileStore {
    fn list_profiles(&self) -> Result<Vec<brouter_mcp::ProfileInfo>, brouter_mcp::ProfileRepoError> {
        let list = ProfileStore::list_profiles(self).map_err(map_repo_err)?;
        Ok(list.into_iter().map(to_mcp_info).collect())
    }

    fn read_source(&self, name: &str) -> Result<String, brouter_mcp::ProfileRepoError> {
        ProfileStore::read_source(self, name).map_err(map_repo_err)
    }

    fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, brouter_mcp::ProfileRepoError> {
        ProfileStore::get_compiled(self, name, overrides).map_err(map_repo_err)
    }

    fn validate_only(
        &self,
        source: &str,
    ) -> Result<brouter_mcp::ProfileInfo, brouter_mcp::ProfileRepoError> {
        let summary = self.validate_source(source).map_err(map_repo_err)?;
        Ok(to_mcp_info(summary))
    }

    fn upload_custom(
        &self,
        existing_id: Option<&str>,
        source: &str,
    ) -> Result<(String, brouter_mcp::ProfileInfo), brouter_mcp::ProfileRepoError> {
        let (id, summary) =
            ProfileStore::upload_custom_with_summary(self, existing_id, source)
                .map_err(map_repo_err)?;
        Ok((id, to_mcp_info(summary)))
    }

    fn upload_custom_with_hook(
        &self,
        existing_id: Option<&str>,
        source: &str,
        before_commit: &mut dyn FnMut() -> Result<(), brouter_mcp::ProfileRepoError>,
    ) -> Result<(String, brouter_mcp::ProfileInfo), brouter_mcp::ProfileRepoError> {
        let (id, summary) =
            self.upload_custom_inner(existing_id, source, before_commit, map_repo_err)?;
        Ok((id, to_mcp_info(summary)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_BRF: &str =
        "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n";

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
    fn upload_rejects_dangling_symlink_without_leaking_path() {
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
            .expect_err("dangling symlink must be rejected");
        let msg = err.to_string();
        assert!(
            !msg.contains(&custom_dir.display().to_string()),
            "error leaked filesystem path: {msg}"
        );

        let _ = fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn memory_custom_evicts_oldest_instead_of_clearing_all() {
        let profiles_dir = fixtures_profiles_dir();
        let store = ProfileStore::new(
            &profiles_dir.join("lookups.dat"),
            &profiles_dir,
            None,
            None,
        )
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
        assert_eq!(store.memory_custom.lock().unwrap().len(), MAX_MEMORY_CUSTOM_PROFILES);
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

        store.upload_custom(Some("custom_one"), MINIMAL_BRF).unwrap();
        store.upload_custom(Some("custom_two"), MINIMAL_BRF).unwrap();

        // Overwrite existing id still succeeds
        store.upload_custom(Some("custom_one"), MINIMAL_BRF).unwrap();

        // Creating a third new file is rejected
        let err = store
            .upload_custom(Some("custom_three"), MINIMAL_BRF)
            .expect_err("cap should reject new profile");
        assert!(matches!(err, ProfileStoreError::LimitReached));

        let _ = fs::remove_dir_all(&custom_dir);
    }
}

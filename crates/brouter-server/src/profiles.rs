//! Profile registry, compilation cache, and custom `.brf` upload store
//! matching `ProfileCache` and `ProfileUploadHandler`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_expressions::{CompiledProfile, LookupMetadata, ProfileParamMeta};
use serde::Serialize;
use thiserror::Error;

pub const CUSTOM_PREFIX: &str = "custom_";
pub const SHARED_PREFIX: &str = "shared_";
const MAX_PROFILE_BYTES: usize = 512 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;
const MAX_MEMORY_CUSTOM_PROFILES: usize = 256;

#[derive(Debug, Error)]
pub enum ProfileStoreError {
    #[error("profile not found: {0}")]
    NotFound(String),

    #[error("invalid profile name: {0}")]
    InvalidName(String),

    #[error("profile too large (max {MAX_PROFILE_BYTES} bytes)")]
    TooLarge,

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

/// Thread-safe `.brf` profile loader, validator, upload store, and compiled-profile cache.
#[derive(Debug)]
pub struct ProfileStore {
    lookups: Arc<LookupMetadata>,
    profiles_dir: PathBuf,
    custom_dir: Option<PathBuf>,
    shared_dir: Option<PathBuf>,
    /// In-memory custom profiles fallback `(generation, source)` when no `custom_dir` is configured.
    memory_custom: RwLock<HashMap<String, (u64, String)>>,
    cache: RwLock<HashMap<CacheKey, CacheEntry>>,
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
            memory_custom: RwLock::new(HashMap::new()),
            cache: RwLock::new(HashMap::new()),
            upload_seq: AtomicU64::new(1),
        })
    }

    pub fn lookups(&self) -> &Arc<LookupMetadata> {
        &self.lookups
    }

    /// Validates that a profile identifier contains no path separators or traversal.
    fn validate_id(name: &str) -> Result<&str, ProfileStoreError> {
        let trimmed = name.strip_suffix(".brf").unwrap_or(name);
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(ProfileStoreError::InvalidName(name.to_owned()));
        }
        Ok(trimmed)
    }

    fn reject_symlink(path: &Path) -> Result<Option<SystemTime>, ProfileStoreError> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(ProfileStoreError::InvalidName(path.display().to_string()));
        }
        Ok(meta.modified().ok())
    }

    fn resolve_path(&self, clean: &str) -> Option<PathBuf> {
        if let Some(custom_id) = clean.strip_prefix(CUSTOM_PREFIX) {
            if let Some(dir) = &self.custom_dir {
                let path = dir.join(format!("{custom_id}.brf"));
                if path.exists() {
                    return Some(path);
                }
            }
            return None;
        }
        if let Some(shared_id) = clean.strip_prefix(SHARED_PREFIX) {
            if let Some(dir) = &self.shared_dir {
                let path = dir.join(format!("{shared_id}.brf"));
                if path.exists() {
                    return Some(path);
                }
            }
            return None;
        }
        let path = self.profiles_dir.join(format!("{clean}.brf"));
        if path.exists() { Some(path) } else { None }
    }

    fn resolve_source(&self, name: &str) -> Result<(String, SourceVersion), ProfileStoreError> {
        let clean = Self::validate_id(name)?;
        if let Some(path) = self.resolve_path(clean) {
            let mtime = Self::reject_symlink(&path)?;
            return Ok((fs::read_to_string(path)?, SourceVersion::Disk(mtime)));
        }
        if clean.starts_with(CUSTOM_PREFIX)
            && let Ok(guard) = self.memory_custom.read()
            && let Some((gen_id, src)) = guard.get(clean)
        {
            return Ok((src.clone(), SourceVersion::Memory(*gen_id)));
        }
        Err(ProfileStoreError::NotFound(clean.to_owned()))
    }

    fn current_source_version(&self, clean: &str) -> Result<Option<SourceVersion>, ProfileStoreError> {
        if let Some(path) = self.resolve_path(clean) {
            return Ok(Some(SourceVersion::Disk(Self::reject_symlink(&path)?)));
        }
        if clean.starts_with(CUSTOM_PREFIX)
            && let Ok(guard) = self.memory_custom.read()
            && let Some((gen_id, _)) = guard.get(clean)
        {
            return Ok(Some(SourceVersion::Memory(*gen_id)));
        }
        Ok(None)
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
            && let Ok(guard) = self.cache.read()
            && let Some(entry) = guard.get(&key)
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
            && let Ok(mut guard) = self.cache.write()
        {
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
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
            None => {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                format!("{CUSTOM_PREFIX}{ts}_{seq}")
            }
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
        let version = if let Some(dir) = &self.custom_dir {
            let final_path = dir.join(format!("{raw_id}.brf"));
            if final_path.exists() {
                Self::reject_symlink(&final_path)?;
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
            if let Err(err) = tmp_file.write_all(body.as_bytes()).and_then(|()| tmp_file.sync_all()) {
                drop(tmp_file);
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
            drop(tmp_file);
            let tmp_mtime = fs::metadata(&tmp_path).and_then(|m| m.modified()).ok();
            if let Err(err) = fs::rename(&tmp_path, &final_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
            SourceVersion::Disk(tmp_mtime)
        } else {
            let gen_id = seq;
            if let Ok(mut guard) = self.memory_custom.write() {
                if guard.len() >= MAX_MEMORY_CUSTOM_PROFILES && !guard.contains_key(&full_id) {
                    guard.clear();
                }
                guard.insert(full_id.clone(), (gen_id, body.to_owned()));
            }
            SourceVersion::Memory(gen_id)
        };

        // Invalidate stale cached variants of this custom profile and seed default
        if let Ok(mut guard) = self.cache.write() {
            guard.retain(|k, _| k.name != full_id);
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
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
                summaries.push(ProfileSummary {
                    name: name.clone(),
                    model: profile.model_class.clone().unwrap_or_else(|| "StdModel".into()),
                    valid_for_bikes: profile.global_bool("validForBikes", false),
                    valid_for_cars: profile.global_bool("validForCars", false),
                    valid_for_foot: profile.global_bool("validForFoot", false),
                    params: profile.declared_params.clone(),
                });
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
}

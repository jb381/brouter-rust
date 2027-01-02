//! Profile registry abstraction used by [`crate::RouteService`] and the MCP adapter.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use brouter_expressions::CompiledProfile;

use crate::profiles::{ProfileStoreError, ProfileSummary};

/// Full identity of a profile source snapshot, used in finished-route cache keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProfileSourceVersion {
    /// On-disk `.brf` file metadata (`lstat` stamp).
    Disk {
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
    },
    /// In-memory custom profile generation counter.
    Memory(u64),
}

/// Thread-safe profile registry, implemented by [`crate::ProfileStore`].
pub trait ProfileRepository: Send + Sync + std::fmt::Debug {
    fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError>;
    fn read_source(&self, name: &str) -> Result<String, ProfileStoreError>;
    fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError>;

    /// Returns the current source snapshot for `name`, without compiling it.
    fn source_version(&self, name: &str) -> Result<Option<ProfileSourceVersion>, ProfileStoreError> {
        let _ = name;
        Ok(None)
    }

    /// Compiles `name` and also reports the exact source snapshot used when available.
    fn get_compiled_with_version(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<(Arc<CompiledProfile>, Option<ProfileSourceVersion>), ProfileStoreError> {
        Ok((self.get_compiled(name, overrides)?, None))
    }

    /// Returns the sorted override pairs that can affect compilation of `name` at
    /// `expected_version`, or all sorted pairs when the repository cannot cheaply confirm the
    /// valid keys for that exact snapshot without compiling.
    fn canonicalize_overrides(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
        expected_version: Option<&ProfileSourceVersion>,
    ) -> Vec<(String, String)> {
        let _ = (name, expected_version);
        let mut pairs: Vec<(String, String)> = overrides
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        pairs.sort();
        pairs
    }

    fn validate_source(&self, source: &str) -> Result<ProfileSummary, ProfileStoreError>;

    /// Compiles and validates `source`, invokes `before_commit` immediately before mutating
    /// disk/memory state, and commits only if `before_commit` succeeds.
    fn save_custom(
        &self,
        existing_id: Option<&str>,
        source: &str,
        before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
    ) -> Result<(String, ProfileSummary), ProfileStoreError>;
}

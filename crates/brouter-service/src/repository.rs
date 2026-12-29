//! Profile registry abstraction used by [`crate::RouteService`] and the MCP adapter.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_expressions::CompiledProfile;

use crate::profiles::{ProfileStoreError, ProfileSummary};

/// Thread-safe profile registry, implemented by [`crate::ProfileStore`].
pub trait ProfileRepository: Send + Sync + std::fmt::Debug {
    fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError>;
    fn read_source(&self, name: &str) -> Result<String, ProfileStoreError>;
    fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError>;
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

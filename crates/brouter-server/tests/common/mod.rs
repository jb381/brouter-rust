//! Shared test fixture helpers for `brouter-server` integration tests.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_map_creator::{MapCreatorConfig, build_segments};
use brouter_server::profiles::ProfileStore;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Temporary directory removed automatically when dropped.
pub struct TempDirGuard(pub PathBuf);

impl TempDirGuard {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn temp_dir(prefix: &str) -> TempDirGuard {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    TempDirGuard(std::env::temp_dir().join(format!("{prefix}_{nonce}_{seq}")))
}

pub fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn profiles_dir() -> PathBuf {
    workspace_root().join("fixtures/profiles2")
}

/// Compiles the Dreieich `.pbf` test fixture into `.rd5` segments under `seg_dir`.
pub fn build_dreieich_segments(seg_dir: &Path) {
    let root = workspace_root();
    let profiles = root.join("fixtures/profiles2");
    let map_creator = root.join("fixtures/map-creator");
    build_segments(&MapCreatorConfig {
        pbf_path: map_creator.join("dreieich.pbf"),
        lookups_path: profiles.join("lookups.dat"),
        filter_profile_path: profiles.join("all.brf"),
        report_profile_path: Some(profiles.join("trekking.brf")),
        check_profile_path: Some(profiles.join("softaccess.brf")),
        elevation_dir: Some(map_creator),
        elevation_fallback_dir: None,
        output_dir: seg_dir.to_path_buf(),
        skip_encoding_check: true,
    })
    .expect("build_segments failed");
}

pub fn new_profile_store(custom_dir: Option<PathBuf>) -> Arc<ProfileStore> {
    let dir = profiles_dir();
    Arc::new(
        ProfileStore::new(&dir.join("lookups.dat"), dir, custom_dir, None)
            .expect("ProfileStore::new"),
    )
}

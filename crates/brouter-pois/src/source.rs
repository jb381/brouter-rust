//! Storage-independent [`PoiSource`] abstraction and in-memory implementation.
//!
//! Shared across `brouter-server` (filesystem/GCS FUSE + LRU cache), `brouter-mcp`, tests,
//! and future browser-side Offline WASM `.bpoi` tile loading.

use std::collections::BTreeMap;
#[cfg(feature = "codec")]
use std::sync::Arc;

#[cfg(feature = "codec")]
use crate::codec::BpoiTile;
use crate::coverage::{PoiManifest, PoiManifestTile};
use crate::error::Result;
use crate::geometry::{CoverageMask, TileCoord};

/// Immutable validated manifest snapshot shared across concurrent query workers.
#[derive(Debug, Clone)]
pub struct PoiManifestSnapshot {
    pub manifest: PoiManifest,
    pub tiles: BTreeMap<TileCoord, (PoiManifestTile, CoverageMask)>,
    pub present_tile_count: usize,
    pub empty_tile_count: usize,
    pub total_records: u64,
}

impl PoiManifestSnapshot {
    pub fn from_manifest(manifest: PoiManifest) -> Result<Self> {
        let validated = manifest.validate()?;
        let mut tiles = BTreeMap::new();
        let mut present_tile_count = 0usize;
        let mut empty_tile_count = 0usize;
        let mut total_records = 0u64;
        for (coord, entry) in validated {
            let mask = entry.coverage_mask()?;
            match entry.state {
                crate::coverage::TileState::Present => {
                    present_tile_count += 1;
                    total_records = total_records.saturating_add(u64::from(entry.records));
                }
                crate::coverage::TileState::Empty => {
                    empty_tile_count += 1;
                }
            }
            tiles.insert(coord, (entry, mask));
        }
        Ok(Self {
            manifest,
            tiles,
            present_tile_count,
            empty_tile_count,
            total_records,
        })
    }
}

/// Read-only storage backend for querying indexed `.bpoi` releases.
#[cfg(feature = "codec")]
pub trait PoiSource: Send + Sync + std::fmt::Debug {
    /// Returns the currently active validated release snapshot, or `None` if no valid release is
    /// installed/available.
    fn current_snapshot(&self) -> Option<Arc<PoiManifestSnapshot>>;

    /// Loads (or retrieves from cache) the decoded `.bpoi` tile belonging to `release`.
    ///
    /// Returning `Ok(None)` or `Err(_)` for a tile listed as `Present` causes the query engine to
    /// downgrade coverage rather than falsely treating the tile as empty.
    fn load_tile(&self, release: &str, tile: TileCoord) -> Result<Option<Arc<BpoiTile>>>;
}

/// Simple in-memory [`PoiSource`] for unit tests, synthetic pipelines, and browser WASM tiles.
#[cfg(feature = "codec")]
#[derive(Debug, Default)]
pub struct MemoryPoiSource {
    snapshot: Option<Arc<PoiManifestSnapshot>>,
    tiles: BTreeMap<TileCoord, Arc<BpoiTile>>,
}

#[cfg(feature = "codec")]
impl MemoryPoiSource {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_snapshot(
        snapshot: PoiManifestSnapshot,
        tiles: BTreeMap<TileCoord, Arc<BpoiTile>>,
    ) -> Self {
        Self {
            snapshot: Some(Arc::new(snapshot)),
            tiles,
        }
    }
}

#[cfg(feature = "codec")]
impl PoiSource for MemoryPoiSource {
    fn current_snapshot(&self) -> Option<Arc<PoiManifestSnapshot>> {
        self.snapshot.clone()
    }

    fn load_tile(&self, release: &str, tile: TileCoord) -> Result<Option<Arc<BpoiTile>>> {
        let Some(snap) = &self.snapshot else {
            return Ok(None);
        };
        if snap.manifest.release != release {
            return Ok(None);
        }
        Ok(self.tiles.get(&tile).cloned())
    }
}

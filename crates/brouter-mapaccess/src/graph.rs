//! Arena-backed OSM routing graph, `DirectWeaver`, and `NodesCache`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use brouter_codec::{
    DecodedTile, TileLink, TileRestriction, TileVisitor, WaypointMatcher, shrink_morton,
};
use brouter_expressions::WayEvaluator;
use brouter_util::{FastBuildHasher, RawCoord};

use crate::error::{MapAccessError, Result};
use crate::geometry::{TransferNode, decode_geometry};
use crate::osm_file::OsmFile;
use crate::source::{SegmentSource, segment_base_name};
use crate::turn_restriction::TurnRestriction;
use crate::waypoint::{
    MatchedWaypoint, NodePairSet, WaypointMatcherImpl, WaypointType, waypoint_needs_snapping,
};

const RETRY_RANGE: f64 = 250.0;
const MAX_DYNAMIC_CATCHES: i32 = 20;

/// Sentinel for absent `LinkId` stored in compact `u32` slots.
pub const NO_LINK: u32 = u32::MAX;
/// Sentinel for empty slots in `GraphArena::by_pos` open-addressed hash table.
const EMPTY_NODE_SLOT: u32 = u32::MAX;
/// Initial power-of-two capacity for `GraphArena::by_pos` on first insert.
const BY_POS_INITIAL_CAP: usize = 64;
/// Sentinel for absent byte-blob handle.
const NO_BLOB: u32 = u32::MAX;
/// High-bit tag in `BlobRef`: handle encodes a dense interned description index into `interned_descs`.
const INTERNED_BLOB_BIT: u32 = 0x8000_0000;
/// Bit 30 tag in `BlobRef`: handle encodes an index into `overflow_blobs` (for blobs >= 16 KiB or > 1 GiB offset).
const OVERFLOW_BLOB_BIT: u32 = 0x4000_0000;
/// Payload mask for inline/overflow/interned `BlobRef` indices (up to 1 GiB inline blob arena).
const BLOB_PAYLOAD_MASK: u32 = 0x3fff_ffff;
/// Maximum byte length encoded inline with a 1- or 2-byte LEB128 length prefix inside `blobs`.
const MAX_INLINE_BLOB_LEN: usize = 16_383;
/// Tiles a request keeps at hand itself, so sources without a tile cache (offline routing in the
/// browser, `--tile-cache-mb 0`) decode them only once.
const MAX_REUSED_TILES_BYTES: usize = 8 * 1024 * 1024;
/// Threshold above which `NodesCache::reset_graph` releases arena backing allocations instead of reusing.
const ARENA_RELEASE_THRESHOLD_BYTES: usize = 4 * 1024 * 1024;

static NEXT_ARENA_GEN: AtomicUsize = AtomicUsize::new(1);

const NODE_HOLLOW_BIT: u8 = 1;
const NODE_HAS_RESTRICTIONS_BIT: u8 = 2;

/// Compact 4-byte handle to an immutable byte slice stored in `GraphArena`.
///
/// Encoding:
/// - `u32::MAX` (`NONE`): absent
/// - bit 31 set (`INTERNED_BLOB_BIT`): dense interned description ID into `GraphArena::interned_descs`
/// - bit 30 set (`OVERFLOW_BLOB_BIT`): index into `GraphArena::overflow_blobs`
/// - otherwise: byte offset into `GraphArena::blobs` where a 1–2 byte varint length precedes the slice
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobRef(u32);

impl BlobRef {
    pub const NONE: Self = Self(NO_BLOB);

    #[inline]
    pub const fn is_some(self) -> bool {
        self.0 != NO_BLOB
    }

    /// Returns the dense interned description ID if this handle was created by `push_interned_blob`.
    #[inline]
    pub const fn interned_id(self) -> Option<u32> {
        if self.0 != NO_BLOB && (self.0 & INTERNED_BLOB_BIT) != 0 {
            Some(self.0 & !INTERNED_BLOB_BIT)
        } else {
            None
        }
    }
}

/// Dense index into `GraphArena::nodes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// Dense index into `GraphArena::links`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkId(pub u32);

/// One node in the routing graph arena (20 bytes, `Copy`, zero per-node heap allocations).
#[derive(Debug, Clone, Copy)]
pub struct OsmNode {
    pub coord: RawCoord,
    pub first_link: u32,
    desc: BlobRef,
    pub selev: i16,
    pub visit_id: u8,
    flags: u8,
}

impl OsmNode {
    pub fn new_hollow(coord: RawCoord) -> Self {
        Self {
            coord,
            first_link: NO_LINK,
            desc: BlobRef::NONE,
            selev: -12345,
            visit_id: 0,
            flags: NODE_HOLLOW_BIT,
        }
    }

    #[inline]
    pub fn is_hollow(&self) -> bool {
        (self.flags & NODE_HOLLOW_BIT) != 0
    }

    #[inline]
    pub fn set_hollow(&mut self, hollow: bool) {
        if hollow {
            self.flags |= NODE_HOLLOW_BIT;
        } else {
            self.flags &= !NODE_HOLLOW_BIT;
        }
    }

    #[inline]
    pub fn has_restrictions(&self) -> bool {
        (self.flags & NODE_HAS_RESTRICTIONS_BIT) != 0
    }

    #[inline]
    pub fn has_links(&self) -> bool {
        self.first_link != NO_LINK
    }

    #[inline]
    pub fn first_link_id(&self) -> Option<LinkId> {
        (self.first_link != NO_LINK).then_some(LinkId(self.first_link))
    }

    /// Returns the dense interned description ID for O(1) evaluator cache lookup, if interned.
    #[inline]
    pub fn desc_id(&self) -> Option<u32> {
        self.desc.interned_id()
    }

    /// Returns true if this node carries a tag description (without resolving its bytes).
    #[inline]
    pub fn has_description(&self) -> bool {
        self.desc.is_some()
    }
}

/// Shared undirected/bidirectional link connecting `n1` (forward source) to `n2` (forward target).
/// Compact 24-byte `Copy` layout with zero per-link heap allocations.
#[derive(Debug, Clone, Copy)]
pub struct OsmLink {
    pub n1: NodeId,
    pub n2: NodeId,
    pub next_n1: u32,
    pub next_n2: u32,
    desc: BlobRef,
    geom: BlobRef,
}

impl OsmLink {
    #[inline]
    pub fn is_reverse(&self, source: NodeId) -> bool {
        self.n1 != source
    }

    #[inline]
    pub fn target(&self, source: NodeId) -> NodeId {
        if self.n1 == source { self.n2 } else { self.n1 }
    }

    #[inline]
    pub fn next(&self, source: NodeId) -> Option<LinkId> {
        let raw = if self.n1 == source {
            self.next_n1
        } else {
            self.next_n2
        };
        (raw != NO_LINK).then_some(LinkId(raw))
    }

    #[inline]
    pub fn has_description(&self) -> bool {
        self.desc.is_some()
    }

    /// Returns the dense interned description ID for O(1) evaluator cache lookup, if interned.
    #[inline]
    pub fn desc_id(&self) -> Option<u32> {
        self.desc.interned_id()
    }
}

#[inline]
fn hash_bytes_64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn desc_probe_index(h: u64, mask: usize) -> usize {
    ((h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd) >> 32) as usize & mask
}

/// Full 64-bit SplitMix64 avalanche for packed `(ilon, ilat)` coordinates, eliminating
/// linear-probing clustering across spatially adjacent OSM nodes.
#[inline]
fn hash_coord_key(key: u64) -> u64 {
    let mut z = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Approximate heap bytes backing a `std::collections::HashMap` (hashbrown power-of-two
/// bucket table storing `(K, V)` + 1 control byte per bucket).
#[inline]
fn hashmap_approx_bytes<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    let cap = map.capacity();
    if cap == 0 {
        return 0;
    }
    let buckets = if cap < 4 {
        4
    } else {
        let min_buckets = (cap / 7)
            .saturating_mul(8)
            .saturating_add(((cap % 7) * 8) / 7);
        min_buckets.checked_next_power_of_two().unwrap_or(usize::MAX)
    };
    buckets.saturating_mul(std::mem::size_of::<(K, V)>() + 1)
}

/// Snapshot of heap memory held by a [`GraphArena`], useful for diagnostics and regression tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GraphMemoryStats {
    pub nodes_bytes: usize,
    pub links_bytes: usize,
    pub blobs_bytes: usize,
    pub by_pos_bytes: usize,
    pub intern_bytes: usize,
    pub restrictions_bytes: usize,
}

impl GraphMemoryStats {
    #[inline]
    pub const fn total_bytes(&self) -> usize {
        self.nodes_bytes
            + self.links_bytes
            + self.blobs_bytes
            + self.by_pos_bytes
            + self.intern_bytes
            + self.restrictions_bytes
    }
}

/// Per-tile node directory: Morton-sorted node IDs of a woven tile plus the `NodeId` mapping.
///
/// Nodes of a tile were pushed consecutively except for pre-existing border proxies, so only
/// those proxies need explicit entries in `proxies` (sorted by `node_idx`).
#[derive(Debug)]
struct TileDir {
    lon_base: i32,
    lat_base: i32,
    morton_ids: Box<[u32]>,
    base_node: u32,
    proxies: Box<[(u32, u32)]>,
}

impl TileDir {
    #[inline]
    fn lookup(&self, coord: RawCoord) -> Option<NodeId> {
        let m = shrink_morton(self.lon_base, self.lat_base, coord.pack_id());
        let idx = self.morton_ids.binary_search(&m).ok()? as u32;
        let p = self.proxies.partition_point(|&(ni, _)| ni < idx);
        if let Some(&(ni, nid)) = self.proxies.get(p)
            && ni == idx
        {
            return Some(NodeId(nid));
        }
        Some(NodeId(self.base_node + (idx - p as u32)))
    }
}

/// Contiguous arena storing all woven OSM nodes, links, and byte blobs with O(1) coordinate lookup.
#[derive(Debug)]
pub struct GraphArena {
    generation: usize,
    nodes: Vec<OsmNode>,
    links: Vec<OsmLink>,
    blobs: Vec<u8>,
    overflow_blobs: Vec<Box<[u8]>>,
    interned_descs: Vec<BlobRef>,
    interned_hashes: Vec<u64>,
    desc_slots: Vec<u32>,
    /// Append-only open-addressed linear-probing table of `NodeId` indices (`EMPTY_NODE_SLOT` = empty),
    /// used when nodes are not indexed by tile directories (standalone arenas and mixed-divisor fallback).
    by_pos: Vec<u32>,
    /// Cell size of the active tile directory mode (`0` = legacy `by_pos` mode).
    tile_cell_size: i32,
    /// True once mixed cell sizes or an irregular tile forced the fallback to `by_pos` mode.
    tile_index_failed: bool,
    /// Woven-tile node directories keyed by `(lon_idx, lat_idx)` for `tile_cell_size`.
    tile_dirs: HashMap<(i32, i32), TileDir, FastBuildHasher>,
    /// Coordinate -> `NodeId` for hollow proxies not yet matched to a woven tile (and orphans).
    proxy_nodes: HashMap<u64, NodeId, FastBuildHasher>,
    /// Pending proxy node IDs grouped by target tile key, consumed when that tile is woven.
    pending_proxies: HashMap<(i32, i32), Vec<NodeId>, FastBuildHasher>,
    restrictions: HashMap<NodeId, Vec<TurnRestriction>, FastBuildHasher>,
}

impl Default for GraphArena {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphArena {
    pub fn new() -> Self {
        Self {
            generation: NEXT_ARENA_GEN.fetch_add(1, Ordering::Relaxed),
            nodes: Vec::new(),
            links: Vec::new(),
            blobs: Vec::new(),
            overflow_blobs: Vec::new(),
            interned_descs: Vec::new(),
            interned_hashes: Vec::new(),
            desc_slots: Vec::new(),
            by_pos: Vec::new(),
            tile_cell_size: 0,
            tile_index_failed: false,
            tile_dirs: HashMap::default(),
            proxy_nodes: HashMap::default(),
            pending_proxies: HashMap::default(),
            restrictions: HashMap::default(),
        }
    }

    /// Monotonic generation ID identifying this arena's interned description table.
    /// Increments on every `new()` and `clear()`, allowing evaluators to key fast O(1) ID caches safely.
    #[inline]
    pub const fn generation(&self) -> usize {
        self.generation
    }

    pub fn clear(&mut self) {
        self.generation = NEXT_ARENA_GEN.fetch_add(1, Ordering::Relaxed);
        self.nodes.clear();
        self.links.clear();
        self.blobs.clear();
        self.overflow_blobs.clear();
        self.interned_descs.clear();
        self.interned_hashes.clear();
        self.desc_slots.fill(0);
        self.by_pos.fill(EMPTY_NODE_SLOT);
        self.tile_index_failed = false;
        self.tile_dirs.clear();
        self.proxy_nodes.clear();
        self.pending_proxies.clear();
        self.restrictions.clear();
    }

    /// Returns approximate allocated heap bytes across all arena buffers.
    pub fn memory_stats(&self) -> GraphMemoryStats {
        let overflow_bytes: usize = self.overflow_blobs.capacity() * std::mem::size_of::<Box<[u8]>>()
            + self.overflow_blobs.iter().map(|b| b.len()).sum::<usize>();
        let restrictions_bytes = hashmap_approx_bytes(&self.restrictions)
            + self
                .restrictions
                .values()
                .map(|v| v.capacity() * std::mem::size_of::<TurnRestriction>())
                .sum::<usize>();
        let tile_dir_bytes = hashmap_approx_bytes(&self.tile_dirs)
            + self
                .tile_dirs
                .values()
                .map(|d| {
                    std::mem::size_of::<TileDir>()
                        + d.morton_ids.len() * std::mem::size_of::<u32>()
                        + d.proxies.len() * 2 * std::mem::size_of::<u32>()
                })
                .sum::<usize>()
            + hashmap_approx_bytes(&self.proxy_nodes)
            + hashmap_approx_bytes(&self.pending_proxies)
            + self
                .pending_proxies
                .values()
                .map(|v| v.capacity() * std::mem::size_of::<NodeId>())
                .sum::<usize>();
        GraphMemoryStats {
            nodes_bytes: self.nodes.capacity() * std::mem::size_of::<OsmNode>(),
            links_bytes: self.links.capacity() * std::mem::size_of::<OsmLink>(),
            blobs_bytes: self.blobs.capacity()
                + overflow_bytes
                + self.interned_descs.capacity() * std::mem::size_of::<BlobRef>(),
            by_pos_bytes: self.by_pos.capacity() * std::mem::size_of::<u32>() + tile_dir_bytes,
            intern_bytes: self.desc_slots.capacity() * std::mem::size_of::<u32>()
                + self.interned_hashes.capacity() * std::mem::size_of::<u64>(),
            restrictions_bytes,
        }
    }

    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> &OsmNode {
        &self.nodes[id.0 as usize]
    }

    #[inline]
    pub fn node_mut(&mut self, id: NodeId) -> &mut OsmNode {
        &mut self.nodes[id.0 as usize]
    }

    #[inline]
    pub fn link(&self, id: LinkId) -> &OsmLink {
        &self.links[id.0 as usize]
    }

    /// Appends an immutable byte slice into the contiguous blob arena (with overflow fallback).
    pub fn push_blob(&mut self, data: &[u8]) -> BlobRef {
        if data.len() <= MAX_INLINE_BLOB_LEN
            && let Ok(off) = u32::try_from(self.blobs.len())
            && off <= BLOB_PAYLOAD_MASK
        {
            let len = data.len();
            if len < 128 {
                self.blobs.push(len as u8);
            } else {
                self.blobs.push(((len & 0x7f) as u8) | 0x80);
                self.blobs.push((len >> 7) as u8);
            }
            self.blobs.extend_from_slice(data);
            return BlobRef(off);
        }
        let idx = self.overflow_blobs.len() as u32;
        self.overflow_blobs.push(data.to_vec().into_boxed_slice());
        BlobRef(OVERFLOW_BLOB_BIT | idx)
    }

    /// Deduplicates an immutable tag-description byte slice across the entire `GraphArena` and
    /// assigns a dense `desc_id` so evaluators can use O(1) flat array lookup during A\*.
    pub fn push_interned_blob(&mut self, data: &[u8]) -> BlobRef {
        self.push_interned_blob_with_hash(data, hash_bytes_64(data))
    }

    fn push_interned_blob_with_hash(&mut self, data: &[u8], h: u64) -> BlobRef {
        if !self.desc_slots.is_empty() {
            let mask = self.desc_slots.len() - 1;
            let mut idx = desc_probe_index(h, mask);
            loop {
                let slot = self.desc_slots[idx];
                if slot == 0 {
                    break;
                }
                let id = slot - 1;
                if self.interned_hashes[id as usize] == h
                    && self.resolve_raw_blob(self.interned_descs[id as usize]) == Some(data)
                {
                    return BlobRef(INTERNED_BLOB_BIT | id);
                }
                idx = (idx + 1) & mask;
            }
        }

        let raw_ref = self.push_blob(data);
        let new_id = self.interned_descs.len();
        if new_id <= BLOB_PAYLOAD_MASK as usize {
            let id = new_id as u32;
            self.interned_descs.push(raw_ref);
            self.interned_hashes.push(h);
            if self.desc_slots.is_empty() || self.interned_descs.len() > self.desc_slots.len() / 2 {
                let desired = (self.interned_descs.len() * 2).next_power_of_two().max(8);
                self.desc_resize(desired);
            }
            self.desc_insert(id, h);
            BlobRef(INTERNED_BLOB_BIT | id)
        } else {
            raw_ref
        }
    }

    #[inline]
    fn desc_insert(&mut self, id: u32, h: u64) {
        let mask = self.desc_slots.len() - 1;
        let mut idx = desc_probe_index(h, mask);
        while self.desc_slots[idx] != 0 {
            idx = (idx + 1) & mask;
        }
        self.desc_slots[idx] = id + 1;
    }

    fn desc_resize(&mut self, new_len: usize) {
        let old = std::mem::replace(&mut self.desc_slots, vec![0u32; new_len]);
        let mask = new_len - 1;
        for slot in old {
            if slot != 0 {
                let id = slot - 1;
                let h = self.interned_hashes[id as usize];
                let mut idx = desc_probe_index(h, mask);
                while self.desc_slots[idx] != 0 {
                    idx = (idx + 1) & mask;
                }
                self.desc_slots[idx] = slot;
            }
        }
    }

    #[inline]
    fn resolve_raw_blob(&self, handle: BlobRef) -> Option<&[u8]> {
        let raw = handle.0;
        if raw == NO_BLOB {
            return None;
        }
        if (raw & OVERFLOW_BLOB_BIT) != 0 {
            return self
                .overflow_blobs
                .get((raw & BLOB_PAYLOAD_MASK) as usize)
                .map(AsRef::as_ref);
        }
        let off = raw as usize;
        let b0 = *self.blobs.get(off)?;
        let (start, len) = if b0 < 128 {
            (off + 1, usize::from(b0))
        } else {
            let b1 = *self.blobs.get(off + 1)?;
            (off + 2, usize::from(b0 & 0x7f) | (usize::from(b1) << 7))
        };
        self.blobs.get(start..start + len)
    }

    #[inline]
    fn blob_slice(&self, handle: BlobRef) -> Option<&[u8]> {
        let raw = handle.0;
        if raw == NO_BLOB {
            return None;
        }
        if (raw & INTERNED_BLOB_BIT) != 0 {
            let raw_ref = *self.interned_descs.get((raw & !INTERNED_BLOB_BIT) as usize)?;
            return self.resolve_raw_blob(raw_ref);
        }
        self.resolve_raw_blob(handle)
    }

    #[inline]
    pub fn link_description(&self, link: &OsmLink) -> Option<&[u8]> {
        self.blob_slice(link.desc)
    }

    #[inline]
    pub fn link_geometry(&self, link: &OsmLink) -> Option<&[u8]> {
        self.blob_slice(link.geom)
    }

    #[inline]
    pub fn node_description(&self, node: &OsmNode) -> Option<&[u8]> {
        self.blob_slice(node.desc)
    }

    #[inline]
    pub fn set_node_description(&mut self, id: NodeId, blob: BlobRef) {
        self.nodes[id.0 as usize].desc = blob;
    }

    pub fn add_restriction(&mut self, id: NodeId, tr: TurnRestriction) {
        self.nodes[id.0 as usize].flags |= NODE_HAS_RESTRICTIONS_BIT;
        self.restrictions.entry(id).or_default().push(tr);
    }

    #[inline]
    pub fn node_restrictions(&self, id: NodeId) -> &[TurnRestriction] {
        if !self.nodes[id.0 as usize].has_restrictions() {
            return &[];
        }
        self.restrictions.get(&id).map_or(&[], Vec::as_slice)
    }

    #[inline]
    fn push_hollow_node(&mut self, coord: RawCoord) -> NodeId {
        assert!(
            self.nodes.len() < EMPTY_NODE_SLOT as usize,
            "GraphArena node count overflowed u32::MAX"
        );
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(OsmNode::new_hollow(coord));
        id
    }

    fn rehash_by_pos(&mut self, new_cap: usize) {
        debug_assert!(new_cap.is_power_of_two());
        let mut table = vec![EMPTY_NODE_SLOT; new_cap];
        let mask = new_cap - 1;
        for (node_idx, node) in self.nodes.iter().enumerate() {
            let mut idx = (hash_coord_key(node.coord.pack_id()) as usize) & mask;
            while table[idx] != EMPTY_NODE_SLOT {
                idx = (idx + 1) & mask;
            }
            table[idx] = node_idx as u32;
        }
        self.by_pos = table;
    }

    #[inline]
    fn tile_key(coord: RawCoord, cell_size: i32) -> (i32, i32) {
        (
            coord.ilon.div_euclid(cell_size),
            coord.ilat.div_euclid(cell_size),
        )
    }

    /// Switches this arena from legacy `by_pos` indexing to per-tile node directories.
    fn enable_tile_mode(&mut self, cell_size: i32) {
        if self.tile_index_failed {
            return;
        }
        if self.tile_cell_size != 0 {
            if self.tile_cell_size != cell_size {
                self.fallback_to_legacy();
            }
            return;
        }
        if cell_size <= 0 || cell_size > 32_768 || self.nodes.iter().any(|node| !node.is_hollow()) {
            self.tile_index_failed = true;
            return;
        }
        self.tile_cell_size = cell_size;
        for idx in 0..self.nodes.len() {
            let coord = self.nodes[idx].coord;
            let id = NodeId(idx as u32);
            self.proxy_nodes.insert(coord.pack_id(), id);
            let key = Self::tile_key(coord, cell_size);
            self.pending_proxies.entry(key).or_default().push(id);
        }
        self.by_pos = Vec::new();
    }

    /// Falls back to the global `by_pos` hash table until the next [`Self::clear`].
    fn fallback_to_legacy(&mut self) {
        let new_cap = (self.nodes.len().saturating_mul(2))
            .next_power_of_two()
            .max(BY_POS_INITIAL_CAP);
        self.tile_cell_size = 0;
        self.tile_index_failed = true;
        self.tile_dirs.clear();
        self.proxy_nodes.clear();
        self.pending_proxies.clear();
        self.rehash_by_pos(new_cap);
    }

    /// Looks up an existing `NodeId` by coordinate without inserting a hollow proxy.
    #[inline]
    pub fn node_id(&self, coord: RawCoord) -> Option<NodeId> {
        if self.tile_cell_size != 0 {
            let key = Self::tile_key(coord, self.tile_cell_size);
            if let Some(dir) = self.tile_dirs.get(&key)
                && let Some(id) = dir.lookup(coord)
            {
                return Some(id);
            }
            return self.proxy_nodes.get(&coord.pack_id()).copied();
        }
        let len = self.by_pos.len();
        if len == 0 {
            return None;
        }
        let mask = len - 1;
        let mut idx = (hash_coord_key(coord.pack_id()) as usize) & mask;
        loop {
            let slot = self.by_pos[idx];
            if slot == EMPTY_NODE_SLOT {
                return None;
            }
            if self.nodes[slot as usize].coord == coord {
                return Some(NodeId(slot));
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Returns an existing `NodeId` for `coord`, or inserts a new hollow proxy node.
    #[inline]
    pub fn get_or_create_hollow(&mut self, coord: RawCoord) -> NodeId {
        if self.tile_cell_size != 0 {
            let key = Self::tile_key(coord, self.tile_cell_size);
            let dir_lookup = self.tile_dirs.get(&key).map(|dir| dir.lookup(coord));
            if let Some(Some(id)) = dir_lookup {
                return id;
            }
            if let Some(&id) = self.proxy_nodes.get(&coord.pack_id()) {
                return id;
            }
            let id = self.push_hollow_node(coord);
            self.proxy_nodes.insert(coord.pack_id(), id);
            if dir_lookup.is_none() {
                self.pending_proxies.entry(key).or_default().push(id);
            }
            return id;
        }
        let hash = hash_coord_key(coord.pack_id());
        let len = self.by_pos.len();
        if len != 0 {
            let mask = len - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let slot = self.by_pos[idx];
                if slot == EMPTY_NODE_SLOT {
                    if self.nodes.len() < (len >> 1) {
                        let id = self.push_hollow_node(coord);
                        self.by_pos[idx] = id.0;
                        return id;
                    }
                    break;
                }
                if self.nodes[slot as usize].coord == coord {
                    return NodeId(slot);
                }
                idx = (idx + 1) & mask;
            }
        }
        let new_cap = if len == 0 {
            BY_POS_INITIAL_CAP
        } else {
            len.checked_mul(2).expect("GraphArena::by_pos capacity overflow")
        };
        self.rehash_by_pos(new_cap);
        let id = self.push_hollow_node(coord);
        let mask = new_cap - 1;
        let mut idx = (hash as usize) & mask;
        while self.by_pos[idx] != EMPTY_NODE_SLOT {
            idx = (idx + 1) & mask;
        }
        self.by_pos[idx] = id.0;
        id
    }

    /// Fills `out` with node IDs for an already-woven tile's nodes, in tile node order.
    pub fn fill_woven_tile_node_ids(
        &self,
        tile_lon_base: i32,
        tile_lat_base: i32,
        coords: &[RawCoord],
        out: &mut Vec<Option<NodeId>>,
    ) {
        if self.tile_cell_size != 0 {
            let key = (
                tile_lon_base.div_euclid(self.tile_cell_size),
                tile_lat_base.div_euclid(self.tile_cell_size),
            );
            if let Some(dir) = self.tile_dirs.get(&key) {
                out.clear();
                out.reserve(dir.morton_ids.len());
                let proxies = &dir.proxies;
                let mut pi = 0usize;
                for idx in 0..dir.morton_ids.len() as u32 {
                    let nid = if pi < proxies.len() && proxies[pi].0 == idx {
                        let id = proxies[pi].1;
                        pi += 1;
                        id
                    } else {
                        dir.base_node + (idx - pi as u32)
                    };
                    out.push(Some(NodeId(nid)));
                }
                return;
            }
        }
        out.clear();
        out.extend(coords.iter().map(|&coord| self.node_id(coord)));
    }

    /// Weaves all nodes of a decoded tile into the arena, reusing pending hollow border proxies.
    ///
    /// New nodes receive the same `NodeId` order as calling [`Self::get_or_create_hollow`] for each
    /// coordinate: proxies keep their earlier IDs and all other nodes are appended in tile order.
    pub fn weave_tile_nodes(
        &mut self,
        cell_size: i32,
        tile_lon_base: i32,
        tile_lat_base: i32,
        morton_ids: &[u32],
        coords: &[RawCoord],
        out: &mut Vec<NodeId>,
    ) {
        self.enable_tile_mode(cell_size);
        let key = (
            tile_lon_base.div_euclid(cell_size),
            tile_lat_base.div_euclid(cell_size),
        );
        // The directory needs distinct sorted IDs inside the tile's own cell. Regular map files
        // always have them; anything else, or a tile woven again after an error, uses `by_pos`.
        if self.tile_cell_size != 0
            && (self.tile_dirs.contains_key(&key)
                || !morton_ids.windows(2).all(|pair| pair[0] < pair[1])
                || !coords
                    .iter()
                    .all(|&coord| Self::tile_key(coord, cell_size) == key))
        {
            self.fallback_to_legacy();
        }
        out.clear();
        out.reserve(coords.len());
        if self.tile_cell_size == 0 {
            for &coord in coords {
                let nid = self.get_or_create_hollow(coord);
                let node = self.node_mut(nid);
                if node.is_hollow() {
                    node.set_hollow(false);
                    node.visit_id = 1;
                }
                out.push(nid);
            }
            return;
        }
        debug_assert_eq!(morton_ids.len(), coords.len());
        let pending = self.pending_proxies.remove(&key).unwrap_or_default();
        let mut proxy_pairs: Vec<(u32, u32)> = Vec::with_capacity(pending.len());
        for pid in pending {
            let coord = self.nodes[pid.0 as usize].coord;
            let m = shrink_morton(tile_lon_base, tile_lat_base, coord.pack_id());
            if let Ok(idx) = morton_ids.binary_search(&m) {
                self.proxy_nodes.remove(&coord.pack_id());
                proxy_pairs.push((idx as u32, pid.0));
            }
        }
        proxy_pairs.sort_unstable_by_key(|&(idx, _)| idx);
        let base_node = self.nodes.len() as u32;
        self.nodes.reserve(coords.len());
        let mut pi = 0usize;
        for (node_idx, &coord) in coords.iter().enumerate() {
            let nid = if pi < proxy_pairs.len() && proxy_pairs[pi].0 == node_idx as u32 {
                let id = NodeId(proxy_pairs[pi].1);
                pi += 1;
                id
            } else {
                self.push_hollow_node(coord)
            };
            let node = &mut self.nodes[nid.0 as usize];
            if node.is_hollow() {
                node.set_hollow(false);
                node.visit_id = 1;
            }
            out.push(nid);
        }
        debug_assert_eq!(pi, proxy_pairs.len());
        self.tile_dirs.insert(
            key,
            TileDir {
                lon_base: tile_lon_base,
                lat_base: tile_lat_base,
                morton_ids: morton_ids.to_vec().into_boxed_slice(),
                base_node,
                proxies: proxy_pairs.into_boxed_slice(),
            },
        );
    }

    /// Allocates a new link between `source` and `target` (forward: `n1=source, n2=target`,
    /// reverse: `n1=target, n2=source`).
    pub fn push_link_blobs(
        &mut self,
        source: NodeId,
        target: NodeId,
        is_reverse: bool,
        description: BlobRef,
        geometry: BlobRef,
    ) -> LinkId {
        let (n1, n2) = if is_reverse {
            (target, source)
        } else {
            (source, target)
        };
        let next_n1 = self.nodes[n1.0 as usize].first_link;
        let next_n2 = self.nodes[n2.0 as usize].first_link;
        let link_id = LinkId(self.links.len() as u32);
        self.links.push(OsmLink {
            n1,
            n2,
            next_n1,
            next_n2,
            desc: description,
            geom: geometry,
        });
        self.nodes[n1.0 as usize].first_link = link_id.0;
        self.nodes[n2.0 as usize].first_link = link_id.0;
        link_id
    }

    /// Adds or completes an external link from `source` to `target_coord`, matching `OsmNode.addLink`.
    pub fn add_external_link_blobs(
        &mut self,
        source: NodeId,
        target_coord: RawCoord,
        is_reverse: bool,
        description: BlobRef,
        geometry: BlobRef,
    ) {
        if self.nodes[source.0 as usize].coord == target_coord {
            return; // skip self-ref
        }

        // Check if a link to target_coord already exists on `source`
        let mut existing_link: Option<LinkId> = None;
        let mut cur = self.nodes[source.0 as usize].first_link_id();
        while let Some(lid) = cur {
            let link = &self.links[lid.0 as usize];
            let t = link.target(source);
            if self.nodes[t.0 as usize].coord == target_coord
                && (is_reverse || (!link.has_description() && !link.is_reverse(source)))
            {
                existing_link = Some(lid);
                break;
            }
            cur = link.next(source);
        }

        if let Some(lid) = existing_link {
            if !is_reverse {
                let link = &mut self.links[lid.0 as usize];
                link.desc = description;
                link.geom = geometry;
            }
            return;
        }

        let target = self.get_or_create_hollow(target_coord);
        if is_reverse {
            self.push_link_blobs(source, target, true, BlobRef::NONE, BlobRef::NONE);
        } else {
            self.push_link_blobs(source, target, false, description, geometry);
        }
    }

    /// Iterates all `(LinkId, &OsmLink, target NodeId, is_reverse)` incident to `source`.
    pub fn links_of(&self, source: NodeId) -> LinkIter<'_> {
        LinkIter {
            arena: self,
            source,
            next: self.nodes[source.0 as usize].first_link_id(),
        }
    }
}

#[derive(Debug)]
pub struct LinkIter<'a> {
    arena: &'a GraphArena,
    source: NodeId,
    next: Option<LinkId>,
}

impl<'a> Iterator for LinkIter<'a> {
    type Item = (LinkId, &'a OsmLink, NodeId, bool);

    fn next(&mut self) -> Option<Self::Item> {
        let lid = self.next?;
        let link = self.arena.link(lid);
        let is_rev = link.is_reverse(self.source);
        let target = link.target(self.source);
        self.next = link.next(self.source);
        Some((lid, link, target, is_rev))
    }
}

const INLINE_REVERSE_MATCHES: usize = 8;
type ReverseMatch<'a> = (Option<&'a [u8]>, i16);

struct ReverseMatches<'a> {
    inline: [ReverseMatch<'a>; INLINE_REVERSE_MATCHES],
    inline_len: usize,
    overflow: Vec<ReverseMatch<'a>>,
}

impl<'a> ReverseMatches<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            inline: [(None, 0); INLINE_REVERSE_MATCHES],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, item: ReverseMatch<'a>) {
        if self.inline_len < INLINE_REVERSE_MATCHES {
            self.inline[self.inline_len] = item;
            self.inline_len += 1;
        } else {
            self.overflow.push(item);
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.inline_len == 0
    }

    fn iter(&self) -> impl Iterator<Item = ReverseMatch<'a>> + '_ {
        self.inline[..self.inline_len]
            .iter()
            .copied()
            .chain(self.overflow.iter().copied())
    }
}

/// Shared reverse-link geometry resolution for both `DirectWeaveVisitor` and `MatchOnlyVisitor`.
///
/// Evaluates every matching resolved reverse link in `arena` (supporting parallel links with
/// identical descriptions while never falling back to a mismatched description), and skips
/// unresolved placeholders so no fictitious straight chord is manufactured.
#[allow(clippy::too_many_arguments)]
fn match_reverse_link(
    arena: &GraphArena,
    nid: NodeId,
    link_coord: RawCoord,
    way_desc: &[u8],
    use_as_start: bool,
    trans_scratch: &mut Vec<TransferNode>,
    unresolved: &mut Vec<RawCoord>,
    m: &mut dyn WaypointMatcher,
) -> bool {
    let src_node = arena.node(nid);
    let src_coord = src_node.coord;
    let src_selev = src_node.selev;
    let mut exact_matches = ReverseMatches::new();
    let mut untagged_geom_matches = ReverseMatches::new();

    for (_, link, t, is_rev) in arena.links_of(nid) {
        if !is_rev {
            continue;
        }
        let tn = arena.node(t);
        if tn.coord != link_coord {
            continue;
        }
        let geom = arena.link_geometry(link);
        match arena.link_description(link) {
            Some(d) if d == way_desc => exact_matches.push((geom, tn.selev)),
            Some(_) => {} // Never fall back to a link with a different tag description
            None if geom.is_some() => untagged_geom_matches.push((geom, tn.selev)),
            None => {}
        }
    }

    let candidates = if !exact_matches.is_empty() {
        &exact_matches
    } else if !untagged_geom_matches.is_empty() {
        &untagged_geom_matches
    } else {
        unresolved.push(link_coord);
        return false;
    };

    for (geom_opt, tgt_selev) in candidates.iter() {
        if !m.start(
            src_coord.ilon,
            src_coord.ilat,
            link_coord.ilon,
            link_coord.ilat,
            use_as_start,
        ) {
            continue;
        }
        if let Some(geom) = geom_opt {
            let _ = decode_geometry(
                geom,
                src_coord,
                src_selev,
                link_coord,
                tgt_selev,
                true,
                trans_scratch,
            );
            for tn in trans_scratch.iter() {
                m.transfer_node(tn.coord.ilon, tn.coord.ilat);
            }
        }
        m.end();
    }
    true
}

/// Reusable buffers for loading a tile, hoisted onto `NodesCache`.
#[derive(Debug, Default)]
struct WeaveScratch {
    direct_node_ids: Vec<NodeId>,
    match_node_ids: Vec<Option<NodeId>>,
    trans_scratch: Vec<TransferNode>,
    /// Interned descriptions by position in the tile's tag tables.
    way_desc_blobs: Vec<Option<BlobRef>>,
    node_desc_blobs: Vec<Option<BlobRef>>,
}

struct DirectWeaveVisitor<'a> {
    arena: &'a mut GraphArena,
    scratch: &'a mut WeaveScratch,
    unresolved_reverse: &'a mut Vec<RawCoord>,
    cell_size: i32,
}

impl TileVisitor for DirectWeaveVisitor<'_> {
    fn on_nodes(&mut self, tile: &DecodedTile, coords: &[RawCoord]) {
        let scratch = &mut *self.scratch;
        scratch.way_desc_blobs.clear();
        scratch.way_desc_blobs.resize(tile.way_tag_count(), None);
        scratch.node_desc_blobs.clear();
        scratch.node_desc_blobs.resize(tile.node_tag_count(), None);
        let (lon_base, lat_base) = tile.base_coords();
        self.arena.weave_tile_nodes(
            self.cell_size,
            lon_base,
            lat_base,
            tile.morton_ids(),
            coords,
            &mut scratch.direct_node_ids,
        );
    }

    fn on_restriction(&mut self, r: &TileRestriction) {
        self.arena.add_restriction(
            self.scratch.direct_node_ids[r.node_idx],
            TurnRestriction {
                exceptions: r.exceptions,
                is_positive: r.is_positive,
                from_lon: r.from.ilon,
                from_lat: r.from.ilat,
                to_lon: r.to.ilon,
                to_lat: r.to.ilat,
            },
        );
    }

    fn on_node(&mut self, node_idx: usize, selev: i16, tags: Option<(usize, &[u8])>) {
        let nid = self.scratch.direct_node_ids[node_idx];
        let node_blob = match tags {
            Some((tag_idx, data)) => *self.scratch.node_desc_blobs[tag_idx]
                .get_or_insert_with(|| self.arena.push_interned_blob(data)),
            None => BlobRef::NONE,
        };
        self.arena.node_mut(nid).selev = selev;
        self.arena.set_node_description(nid, node_blob);
    }

    fn on_reverse_match(
        &mut self,
        link: &TileLink<'_>,
        use_as_start: bool,
        m: &mut dyn WaypointMatcher,
    ) {
        let nid = self.scratch.direct_node_ids[link.node_idx];
        let _ = match_reverse_link(
            self.arena,
            nid,
            link.target,
            link.tags,
            use_as_start,
            &mut self.scratch.trans_scratch,
            self.unresolved_reverse,
            m,
        );
    }

    fn on_link(&mut self, link: &TileLink<'_>) {
        let nid = self.scratch.direct_node_ids[link.node_idx];
        let geometry = if link.geometry.is_empty() {
            BlobRef::NONE
        } else {
            self.arena.push_blob(link.geometry)
        };
        let desc = *self.scratch.way_desc_blobs[link.tag_idx]
            .get_or_insert_with(|| self.arena.push_interned_blob(link.tags));

        if link.target_idx != link.node_idx {
            let target_nid = self.scratch.direct_node_ids[link.target_idx];
            self.arena
                .push_link_blobs(nid, target_nid, link.is_reverse, desc, geometry);
        } else {
            self.arena
                .add_external_link_blobs(nid, link.target, link.is_reverse, desc, geometry);
            self.arena.node_mut(nid).visit_id = 1;
        }
    }
}

struct MatchOnlyVisitor<'a> {
    arena: &'a GraphArena,
    scratch: &'a mut WeaveScratch,
    unresolved_reverse: &'a mut Vec<RawCoord>,
}

impl TileVisitor for MatchOnlyVisitor<'_> {
    fn on_nodes(&mut self, tile: &DecodedTile, coords: &[RawCoord]) {
        let (lon_base, lat_base) = tile.base_coords();
        self.arena.fill_woven_tile_node_ids(
            lon_base,
            lat_base,
            coords,
            &mut self.scratch.match_node_ids,
        );
    }

    fn on_reverse_match(
        &mut self,
        link: &TileLink<'_>,
        use_as_start: bool,
        m: &mut dyn WaypointMatcher,
    ) {
        let Some(nid) = self.scratch.match_node_ids[link.node_idx] else {
            self.unresolved_reverse.push(link.target);
            return;
        };
        let _ = match_reverse_link(
            self.arena,
            nid,
            link.target,
            link.tags,
            use_as_start,
            &mut self.scratch.trans_scratch,
            self.unresolved_reverse,
            m,
        );
    }
}

#[derive(Debug)]
struct CachedOsmFile {
    file: Arc<OsmFile>,
    canonical_name: String,
}

/// Tiles already replayed for one [`WaypointMatcher`], keyed by degree and sub-tile index.
type TileReplays = HashMap<(i32, i32, usize), TileReplay, FastBuildHasher>;

#[derive(Debug)]
struct TileReplay {
    /// Matcher state after the replay. Replaying again from the same state changes nothing.
    version: u64,
    /// Reverse-link targets this replay left for the next load that resolves them.
    unresolved_reverse: Vec<RawCoord>,
}

/// Per-degree-square bitset of woven sub-tiles (inline `[u64; 16]` for standard `divisor == 32`).
#[derive(Debug)]
enum WovenTileBits {
    Inline([u64; 16]),
    Heap(Vec<u64>),
}

impl WovenTileBits {
    fn for_divisor(divisor: i32) -> Self {
        if divisor == 32 {
            Self::Inline([0u64; 16])
        } else {
            let d = usize::try_from(divisor).unwrap_or(0).max(1);
            let bits = d.saturating_mul(d);
            Self::Heap(vec![0u64; bits.div_ceil(64).max(1)])
        }
    }

    #[inline]
    fn contains(&self, sub_idx: usize) -> bool {
        let word = sub_idx >> 6;
        let mask = 1u64 << (sub_idx & 63);
        match self {
            Self::Inline(bits) => word < 16 && (bits[word] & mask) != 0,
            Self::Heap(bits) => bits.get(word).is_some_and(|w| (w & mask) != 0),
        }
    }

    #[inline]
    fn insert(&mut self, sub_idx: usize) {
        let word = sub_idx >> 6;
        let mask = 1u64 << (sub_idx & 63);
        match self {
            Self::Inline(bits) if word < 16 => bits[word] |= mask,
            Self::Inline(bits) => {
                let mut heap = vec![0u64; (word + 1).max(16)];
                heap[..16].copy_from_slice(bits);
                heap[word] |= mask;
                *self = Self::Heap(heap);
            }
            Self::Heap(bits) => {
                if word >= bits.len() {
                    bits.resize(word + 1, 0);
                }
                bits[word] |= mask;
            }
        }
    }
}

/// High-level node & tile cache managing `.rd5` files and lazy tile weaving into `GraphArena`.
#[derive(Debug)]
pub struct NodesCache {
    source: Arc<dyn SegmentSource>,
    lookup_version: i16,
    osm_files: HashMap<(i32, i32), CachedOsmFile, FastBuildHasher>,
    woven_tiles: HashMap<(i32, i32), WovenTileBits, FastBuildHasher>,
    weave_scratch: WeaveScratch,
    /// Tiles loaded first, which are the ones around the waypoints. Matching and every search
    /// after [`Self::reset_graph`] load them again.
    tiles: HashMap<(i32, i32, usize), Arc<DecodedTile>, FastBuildHasher>,
    tiles_bytes: usize,
    pub arena: GraphArena,
    pub first_file_access_failed: bool,
    pub first_file_access_name: Option<String>,
    pub detailed: bool,
}

impl NodesCache {
    pub fn new(
        source: Arc<dyn SegmentSource>,
        lookup_version: i16,
        detailed: bool,
    ) -> Self {
        Self {
            source,
            lookup_version,
            osm_files: HashMap::default(),
            woven_tiles: HashMap::default(),
            weave_scratch: WeaveScratch::default(),
            tiles: HashMap::default(),
            tiles_bytes: 0,
            arena: GraphArena::new(),
            first_file_access_failed: false,
            first_file_access_name: None,
            detailed,
        }
    }

    /// Resets woven graph state while keeping open `OsmFile` indices.
    ///
    /// Small arenas (`<= 4 MiB`) clear in place to avoid allocator churn on short/medium routes;
    /// larger arenas release backing buffers immediately so peak multi-leg RAM stays bounded.
    pub fn reset_graph(&mut self) {
        if self.arena.memory_stats().total_bytes() > ARENA_RELEASE_THRESHOLD_BYTES {
            self.arena = GraphArena::new();
            self.woven_tiles = HashMap::default();
            self.weave_scratch = WeaveScratch::default();
        } else {
            self.arena.clear();
            self.woven_tiles.clear();
        }
        self.first_file_access_failed = false;
        self.first_file_access_name = None;
    }

    #[inline]
    fn is_woven(&self, lon_degree: i32, lat_degree: i32, sub_idx: usize) -> bool {
        self.woven_tiles
            .get(&(lon_degree, lat_degree))
            .is_some_and(|bits| bits.contains(sub_idx))
    }

    #[inline]
    fn mark_woven(&mut self, lon_degree: i32, lat_degree: i32, sub_idx: usize, divisor: i32) {
        self.woven_tiles
            .entry((lon_degree, lat_degree))
            .and_modify(|bits| bits.insert(sub_idx))
            .or_insert_with(|| {
                let mut bits = WovenTileBits::for_divisor(divisor);
                bits.insert(sub_idx);
                bits
            });
    }

    fn ensure_osm_file(&mut self, lon_degree: i32, lat_degree: i32) -> Result<&OsmFile> {
        let key = (lon_degree, lat_degree);
        let entry = match self.osm_files.entry(key) {
            std::collections::hash_map::Entry::Occupied(occ) => occ.into_mut(),
            std::collections::hash_map::Entry::Vacant(vac) => {
                let file = match self.source.open_osm_file(
                    lon_degree,
                    lat_degree,
                    Some(self.lookup_version),
                )? {
                    Some(osmf) => osmf,
                    None => Arc::new(OsmFile::empty(lon_degree, lat_degree)),
                };
                let canonical_name = format!("{}.rd5", segment_base_name(lon_degree, lat_degree));
                vac.insert(CachedOsmFile {
                    file,
                    canonical_name,
                })
            }
        };
        if self.first_file_access_name.is_none() {
            self.first_file_access_name = Some(entry.canonical_name.clone());
            self.first_file_access_failed = entry.file.filename.is_none();
        }
        Ok(entry.file.as_ref())
    }

    fn read_tile(&mut self, osmf: &Arc<OsmFile>, sub_idx: usize) -> Result<Option<Arc<DecodedTile>>> {
        let key = (osmf.lon_degree, osmf.lat_degree, sub_idx);
        if let Some(tile) = self.tiles.get(&key) {
            return Ok(Some(Arc::clone(tile)));
        }
        let tile = self.source.read_tile(osmf, sub_idx)?;
        if let Some(tile) = &tile {
            let bytes = self.tiles_bytes + tile.memory_bytes();
            if bytes <= MAX_REUSED_TILES_BYTES {
                self.tiles_bytes = bytes;
                self.tiles.insert(key, Arc::clone(tile));
            }
        }
        Ok(tile)
    }

    /// Loads and weaves the 1/32° tile containing `(ilon, ilat)` into `self.arena` if not yet woven.
    pub fn load_tile_for(
        &mut self,
        ilon: i32,
        ilat: i32,
        way_eval: &mut WayEvaluator,
        matcher: Option<&mut dyn WaypointMatcher>,
        force_rematch: bool,
    ) -> Result<bool> {
        self.load_tile_for_inner(ilon, ilat, way_eval, matcher, None, force_rematch, true)
    }

    /// `replays` must only ever be used with the same `matcher`.
    #[allow(clippy::too_many_arguments)]
    fn load_tile_for_inner(
        &mut self,
        ilon: i32,
        ilat: i32,
        way_eval: &mut WayEvaluator,
        mut matcher: Option<&mut dyn WaypointMatcher>,
        mut replays: Option<&mut TileReplays>,
        force_rematch: bool,
        resolve_reverse: bool,
    ) -> Result<bool> {
        let ilon = ilon.rem_euclid(360_000_000);
        let ilat = ilat.clamp(0, 179_999_999);
        let lon_degree = ilon / 1_000_000;
        let lat_degree = ilat / 1_000_000;

        let (has_data, divisor, cell_size) = {
            let osmf = self.ensure_osm_file(lon_degree, lat_degree)?;
            (osmf.has_data(), osmf.divisor, osmf.cell_size)
        };
        if !has_data {
            return Ok(false);
        }

        let lon_idx = ilon / cell_size;
        let lat_idx = ilat / cell_size;
        let sub_idx = ((lat_idx - divisor * lat_degree) * divisor
            + (lon_idx - divisor * lon_degree)) as usize;
        let was_woven = self.is_woven(lon_degree, lat_degree, sub_idx);

        if was_woven && !force_rematch {
            return Ok(true);
        }
        let tile_key = (lon_degree, lat_degree, sub_idx);
        let version = matcher.as_ref().map_or(0, |m| m.state_version());
        let mut unresolved_reverse: Vec<RawCoord> = Vec::new();
        let same_replay = replays
            .as_deref_mut()
            .and_then(|replays| replays.get_mut(&tile_key))
            .filter(|replay| {
                was_woven && replay.version == version && !way_eval.profile().depends_on_order()
            });
        if let Some(replay) = same_replay {
            if resolve_reverse {
                unresolved_reverse = std::mem::take(&mut replay.unresolved_reverse);
            }
        } else {
            let osmf = Arc::clone(&self.osm_files.get(&(lon_degree, lat_degree)).unwrap().file);
            let Some(tile) = self.read_tile(&osmf, sub_idx)? else {
                self.mark_woven(lon_degree, lat_degree, sub_idx, divisor);
                return Ok(true);
            };

            way_eval.set_decode_forbidden(self.detailed);
            let tile_matcher = matcher.as_mut().map(|m| &mut **m as &mut dyn WaypointMatcher);
            if was_woven {
                // Already woven; run waypoint matcher pass over tile while resolving reverse geometry from arena
                let mut visitor = MatchOnlyVisitor {
                    arena: &self.arena,
                    scratch: &mut self.weave_scratch,
                    unresolved_reverse: &mut unresolved_reverse,
                };
                tile.replay(way_eval, tile_matcher, &mut visitor)?;
            } else {
                let mut visitor = DirectWeaveVisitor {
                    arena: &mut self.arena,
                    scratch: &mut self.weave_scratch,
                    unresolved_reverse: &mut unresolved_reverse,
                    cell_size,
                };
                tile.replay(way_eval, tile_matcher, &mut visitor)?;
                self.mark_woven(lon_degree, lat_degree, sub_idx, divisor);
            }
            if let (Some(replays), Some(m)) = (replays.as_deref_mut(), matcher.as_ref()) {
                let pending = if resolve_reverse {
                    Vec::new()
                } else {
                    unresolved_reverse.clone()
                };
                replays.insert(
                    tile_key,
                    TileReplay {
                        version: m.state_version(),
                        unresolved_reverse: pending,
                    },
                );
            }
        }

        if resolve_reverse
            && !unresolved_reverse.is_empty()
            && let Some(m) = matcher
        {
            let mut seen_tiles: HashSet<(i32, i32), FastBuildHasher> = HashSet::default();
            for target in unresolved_reverse {
                let tlon = target.ilon.rem_euclid(360_000_000);
                let tlat = target.ilat.clamp(0, 179_999_999);
                let key = (tlon / cell_size, tlat / cell_size);
                if key == (lon_idx, lat_idx) || !seen_tiles.insert(key) {
                    continue;
                }
                let _ = self.load_tile_for_inner(
                    tlon,
                    tlat,
                    way_eval,
                    Some(&mut *m as &mut dyn WaypointMatcher),
                    replays.as_deref_mut(),
                    true,
                    false,
                )?;
            }
        }
        Ok(true)
    }

    /// Ensures `node_id` is non-hollow by weaving its tile on demand.
    pub fn obtain_non_hollow(
        &mut self,
        node_id: NodeId,
        way_eval: &mut WayEvaluator,
    ) -> Result<bool> {
        if !self.arena.node(node_id).is_hollow() {
            return Ok(true);
        }
        let c = self.arena.node(node_id).coord;
        self.load_tile_for(c.ilon, c.ilat, way_eval, None, false)?;
        Ok(!self.arena.node(node_id).is_hollow())
    }

    /// Ensures all link targets of `node_id` are non-hollow (single-pass stack fast path).
    pub fn expand_hollow_targets(
        &mut self,
        node_id: NodeId,
        way_eval: &mut WayEvaluator,
    ) -> Result<()> {
        const INLINE_HOLLOW_TARGETS: usize = 8;
        let mut inline = [NodeId(0); INLINE_HOLLOW_TARGETS];
        let mut inline_len = 0usize;
        let mut overflow: Vec<NodeId> = Vec::new();

        for (_, _, t, _) in self.arena.links_of(node_id) {
            if self.arena.node(t).is_hollow() {
                if inline_len < INLINE_HOLLOW_TARGETS && overflow.is_empty() {
                    inline[inline_len] = t;
                    inline_len += 1;
                } else {
                    overflow.push(t);
                }
            }
        }
        if inline_len == 0 && overflow.is_empty() {
            return Ok(());
        }
        for &t in &inline[..inline_len] {
            self.obtain_non_hollow(t, way_eval)?;
        }
        for t in overflow {
            self.obtain_non_hollow(t, way_eval)?;
        }
        Ok(())
    }

    /// Loads a start node by coordinate and expands its immediate neighbors.
    pub fn get_start_node(
        &mut self,
        coord: RawCoord,
        way_eval: &mut WayEvaluator,
    ) -> Result<Option<NodeId>> {
        let nid = self.arena.get_or_create_hollow(coord);
        if !self.obtain_non_hollow(nid, way_eval)? {
            return Ok(None);
        }
        self.expand_hollow_targets(nid, way_eval)?;
        Ok(Some(nid))
    }

    /// Matches a list of waypoints to their nearest routable edges in the `.rd5` segments.
    pub fn match_waypoints_to_nodes(
        &mut self,
        waypoints: &mut [MatchedWaypoint],
        max_distance: f64,
        island_pairs: &NodePairSet,
        way_eval: &mut WayEvaluator,
    ) -> Result<bool> {
        let len = waypoints.len();
        let needs_snap: Vec<bool> = (0..len)
            .map(|i| waypoint_needs_snapping(waypoints, i))
            .collect();
        for i in 0..len {
            if !needs_snap[i] {
                waypoints[i].crosspoint = Some(waypoints[i].waypoint);
                if len > 1 && i == len - 1 && waypoints[i - 1].wpt_type == WaypointType::Direct {
                    waypoints[i].wpt_type = WaypointType::Direct;
                }
            }
        }
        if needs_snap.iter().all(|&b| !b) {
            return Ok(true);
        }

        let wp_coords: Vec<RawCoord> = waypoints.iter().map(|w| w.waypoint).collect();
        let use_dynamic = max_distance < 0.0;

        {
            let mut matcher = WaypointMatcherImpl::new(waypoints, max_distance, island_pairs);
            let mut replays = TileReplays::default();
            for (idx, &wp) in wp_coords.iter().enumerate() {
                if !needs_snap[idx] {
                    continue;
                }
                let mut visited = HashSet::new();
                self.preload_position(
                    idx,
                    wp,
                    12_500,
                    1,
                    false,
                    way_eval,
                    &mut matcher,
                    &mut replays,
                    &mut visited,
                )?;
                if matcher.needs_retry(idx, RETRY_RANGE) {
                    let cell_size = 1_000_000 / 32;
                    let max_scale = if use_dynamic { MAX_DYNAMIC_CATCHES } else { 2 };
                    self.preload_position(
                        idx,
                        wp,
                        cell_size,
                        max_scale,
                        use_dynamic,
                        way_eval,
                        &mut matcher,
                        &mut replays,
                        &mut visited,
                    )?;
                }
            }
        }

        if self.first_file_access_failed {
            return Err(MapAccessError::DatafileNotFound(
                self.first_file_access_name
                    .clone()
                    .unwrap_or_else(|| "unknown.rd5".into()),
            ));
        }

        for (i, &req_snap) in needs_snap.iter().enumerate() {
            if req_snap && waypoints[i].crosspoint.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn preload_position(
        &mut self,
        wp_idx: usize,
        c: RawCoord,
        d: i32,
        max_scale: i32,
        use_dynamic_range: bool,
        way_eval: &mut WayEvaluator,
        matcher: &mut WaypointMatcherImpl<'_>,
        replays: &mut TileReplays,
        visited: &mut HashSet<(i32, i32)>,
    ) -> Result<()> {
        let cell_size = 1_000_000 / 32;
        let clon = c.ilon.rem_euclid(360_000_000);
        let clat = c.ilat.clamp(0, 179_999_999);
        let center_key = (clon / cell_size, clat / cell_size);
        if visited.insert(center_key) {
            self.first_file_access_failed = false;
            self.first_file_access_name = None;
            self.load_tile_for_inner(
                clon,
                clat,
                way_eval,
                Some(matcher),
                Some(replays),
                true,
                true,
            )?;
            if self.first_file_access_failed {
                return Err(MapAccessError::DatafileNotFound(
                    self.first_file_access_name
                        .clone()
                        .unwrap_or_else(|| "unknown.rd5".into()),
                ));
            }
        }
        let mut scale = 1;
        while scale <= max_scale {
            for idx_lat in -scale..=scale {
                for idx_lon in -scale..=scale {
                    if idx_lon != 0 || idx_lat != 0 {
                        let lon = (i64::from(c.ilon) + i64::from(d) * i64::from(idx_lon))
                            .rem_euclid(360_000_000) as i32;
                        let lat = (i64::from(c.ilat) + i64::from(d) * i64::from(idx_lat))
                            .clamp(0, 179_999_999) as i32;
                        let key = (lon / cell_size, lat / cell_size);
                        if visited.insert(key) {
                            self.load_tile_for_inner(
                                lon,
                                lat,
                                way_eval,
                                Some(matcher),
                                Some(replays),
                                true,
                                true,
                            )?;
                        }
                    }
                }
            }
            if use_dynamic_range && matcher.has_match_idx(wp_idx) {
                break;
            }
            scale += 1;
        }
        Ok(())
    }

    /// Opens the per-degree tile metadata for `coords` so post-processing sees the same
    /// `elevation_type` values that the original searches would have opened for those nodes.
    pub fn ensure_tile_metadata_for_coords(
        &mut self,
        coords: impl Iterator<Item = RawCoord>,
    ) -> Result<()> {
        let mut seen: HashSet<(i32, i32), FastBuildHasher> = HashSet::default();
        for c in coords {
            let key = (c.ilon / 1_000_000, c.ilat / 1_000_000);
            if seen.insert(key) {
                self.ensure_osm_file(key.0, key.1)?;
            }
        }
        Ok(())
    }

    pub fn elevation_type(&self, ilon: i32, ilat: i32) -> u8 {
        let key = (ilon / 1_000_000, ilat / 1_000_000);
        self.osm_files
            .get(&key)
            .map_or(3, |entry| entry.file.elevation_type)
    }

    /// The elevation type of every 1°×1° tile this cache has opened and found a file for.
    pub fn elevation_types(&self) -> impl Iterator<Item = ((i32, i32), u8)> + '_ {
        self.osm_files
            .iter()
            .filter(|(_, entry)| entry.file.filename.is_some())
            .map(|(&key, entry)| (key, entry.file.elevation_type))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingMatcher {
        transfers: Vec<(i32, i32)>,
    }

    impl WaypointMatcher for RecordingMatcher {
        fn state_version(&self) -> u64 {
            0
        }

        fn start(&mut self, _: i32, _: i32, _: i32, _: i32, _: bool) -> bool {
            true
        }
        fn transfer_node(&mut self, ilon: i32, ilat: i32) {
            self.transfers.push((ilon, ilat));
        }
        fn end(&mut self) {}
    }

    #[test]
    fn recursive_reverse_load_preserves_pending_reverse_targets() {
        use crate::rd5_diff::write_rd5_container_with_minor;
        use crate::source::MemorySegmentSource;
        use brouter_expressions::{CompiledProfile, LookupMetadata, WayEvaluator};
        use brouter_codec::MicroCacheBuilder;

        #[derive(Default)]
        struct StartedMatcher {
            starts: Vec<RawCoord>,
        }
        impl WaypointMatcher for StartedMatcher {
            fn state_version(&self) -> u64 {
                0
            }

            fn start(&mut self, ilon_start: i32, ilat_start: i32, _: i32, _: i32, _: bool) -> bool {
                self.starts.push(RawCoord::new(ilon_start, ilat_start));
                true
            }
            fn transfer_node(&mut self, _: i32, _: i32) {}
            fn end(&mut self) {}
        }

        let lookups = LookupMetadata::from_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/profiles2/lookups.dat"
        ))
        .unwrap();
        let profile = Arc::new(
            CompiledProfile::compile(
                "dummy",
                include_str!("../../../fixtures/profiles2/dummy.brf"),
                Arc::new(lookups.clone()),
                &HashMap::new(),
                false,
            )
            .unwrap(),
        );
        let mut way_eval = WayEvaluator::new(profile);

        let mut ld = lookups.way.new_lookup_data();
        lookups
            .way
            .add_tag_to_data("highway", "residential", &mut ld);
        let tags = lookups.way.encode(&ld).unwrap();

        let divisor = 32i32;
        let cell = 1_000_000 / divisor;
        let lon_deg = 180i32;
        let lat_deg = 90i32;
        let coord = |sub_x: i32, sub_y: i32| {
            RawCoord::new(
                (lon_deg * divisor + sub_x) * cell + 1000,
                (lat_deg * divisor + sub_y) * cell + 1000,
            )
        };
        let node_a = coord(10, 10);
        let node_b = coord(11, 10);
        let node_c = coord(12, 10);

        let make_tile = |sub_x: i32, sub_y: i32, node: RawCoord, links: &[(RawCoord, bool)]| {
            let mut b =
                MicroCacheBuilder::new(lon_deg * divisor + sub_x, lat_deg * divisor + sub_y, divisor);
            {
                let w = b.writer_mut();
                w.write_bool(false);
                w.write_i16(0);
                w.write_var_bytes(None);
                for &(target, is_reverse) in links {
                    let ph = w.write_size_placeholder();
                    w.write_var_i32(target.ilon - node.ilon);
                    w.write_var_i32(target.ilat - node.ilat);
                    w.write_mode_and_desc(is_reverse, Some(&tags));
                    w.inject_size(ph);
                }
            }
            b.finish_node(node.pack_id());
            b.finish().encode().unwrap()
        };

        let mut subs = vec![None; 1024];
        subs[(10 * divisor + 10) as usize] = Some(make_tile(10, 10, node_a, &[(node_b, true)]));
        subs[(10 * divisor + 11) as usize] = Some(make_tile(11, 10, node_b, &[(node_c, true)]));
        subs[(10 * divisor + 12) as usize] = Some(make_tile(12, 10, node_c, &[(node_b, false)]));
        let mut degrees: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        degrees[0] = Some(subs);
        let bytes = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &degrees);
        let mut mem = MemorySegmentSource::new();
        mem.insert("E0_N0", bytes);
        let source: Arc<dyn SegmentSource> = Arc::new(mem);
        let mut cache = NodesCache::new(source, 11, true);
        let mut replays = TileReplays::default();

        let mut matcher = StartedMatcher::default();
        // Center tile A recursively loads B with resolve_reverse = false, dropping B's target C.
        cache
            .load_tile_for_inner(
                node_a.ilon,
                node_a.ilat,
                &mut way_eval,
                Some(&mut matcher),
                Some(&mut replays),
                true,
                true,
            )
            .unwrap();
        assert!(!matcher.starts.contains(&node_c));
        // A later normal load of B must still resolve B's pending reverse target C.
        cache
            .load_tile_for_inner(
                node_b.ilon,
                node_b.ilat,
                &mut way_eval,
                Some(&mut matcher),
                Some(&mut replays),
                true,
                true,
            )
            .unwrap();
        assert!(matcher.starts.contains(&node_c));
    }

    #[test]
    fn direct_weave_reverse_match_scans_all_links() {
        let mut arena = GraphArena::new();
        let c0 = RawCoord::new(188_000_000, 140_000_000);
        let c_target = RawCoord::new(188_001_000, 140_000_000);
        let c_other = RawCoord::new(188_000_000, 140_001_000);
        let n0 = arena.get_or_create_hollow(c0);
        let n_target = arena.get_or_create_hollow(c_target);
        let n_other = arena.get_or_create_hollow(c_other);

        let mut gw = brouter_util::ByteWriter::new();
        // Stored forward from n_target -> n0 (so relative to c_target: -500, +250)
        gw.write_var_i32(-500);
        gw.write_var_i32(250);
        gw.write_var_i32(0);
        let geom_blob = arena.push_blob(gw.as_slice());

        // First push the reverse link (n_target -> n0) with geometry, then push another link so
        // `first_link_id()` points to `n_other` rather than `n_target`.
        arena.push_link_blobs(n0, n_target, true, BlobRef::NONE, geom_blob);
        arena.push_link_blobs(n0, n_other, false, BlobRef::NONE, BlobRef::NONE);

        let mut scratch = WeaveScratch::default();
        scratch.direct_node_ids.push(n0);
        let mut unresolved = Vec::new();
        let mut matcher = RecordingMatcher {
            transfers: Vec::new(),
        };
        let reverse_link = |target| TileLink {
            node_idx: 0,
            target_idx: 0,
            target,
            is_reverse: true,
            tag_idx: 0,
            tags: &[],
            geometry: &[],
        };
        {
            let mut visitor = DirectWeaveVisitor {
                arena: &mut arena,
                scratch: &mut scratch,
                unresolved_reverse: &mut unresolved,
                cell_size: 31_250,
            };
            visitor.on_reverse_match(&reverse_link(c_target), true, &mut matcher);
        }
        assert_eq!(matcher.transfers, vec![(188_000_500, 140_000_250)]);

        // MatchOnlyVisitor must also resolve reverse transfer nodes on already-woven tiles
        scratch.match_node_ids.push(Some(n0));
        let mut rematch_rec = RecordingMatcher {
            transfers: Vec::new(),
        };
        {
            let mut rematch = MatchOnlyVisitor {
                arena: &arena,
                scratch: &mut scratch,
                unresolved_reverse: &mut unresolved,
            };
            rematch.on_reverse_match(&reverse_link(c_target), true, &mut rematch_rec);
        }
        assert_eq!(rematch_rec.transfers, vec![(188_000_500, 140_000_250)]);

        // Unresolved reverse placeholder (desc=NONE, geom=NONE) must not feed matcher (no chord)
        let c_unloaded = RawCoord::new(188_002_000, 140_000_000);
        let n_unloaded = arena.get_or_create_hollow(c_unloaded);
        arena.push_link_blobs(n0, n_unloaded, true, BlobRef::NONE, BlobRef::NONE);
        unresolved.clear();
        let mut unresolved_rec = RecordingMatcher {
            transfers: Vec::new(),
        };
        {
            let mut rematch_unresolved = MatchOnlyVisitor {
                arena: &arena,
                scratch: &mut scratch,
                unresolved_reverse: &mut unresolved,
            };
            rematch_unresolved.on_reverse_match(&reverse_link(c_unloaded), true, &mut unresolved_rec);
        }
        assert!(unresolved_rec.transfers.is_empty());
        assert_eq!(unresolved, vec![c_unloaded]);
    }

    #[test]
    fn desc_intern_handles_hash_collisions_and_clear() {
        let mut arena = GraphArena::new();
        let h = 0xdead_beef_cafe_babe_u64;
        let a1 = arena.push_interned_blob_with_hash(b"highway=cycleway", h);
        let b1 = arena.push_interned_blob_with_hash(b"highway=residential", h);
        let c1 = arena.push_interned_blob_with_hash(b"highway=track", h);
        assert_ne!(a1, b1);
        assert_ne!(b1, c1);
        assert_eq!(arena.push_interned_blob_with_hash(b"highway=cycleway", h), a1);
        assert_eq!(arena.push_interned_blob_with_hash(b"highway=residential", h), b1);
        assert_eq!(arena.push_interned_blob_with_hash(b"highway=track", h), c1);
        assert_eq!(arena.interned_descs.len(), 3);

        // Force table growth across multiple resizes with mixed hashes
        let mut refs = Vec::new();
        for i in 0..64u32 {
            let tag = format!("highway=tag_{i}");
            let r = arena.push_interned_blob(tag.as_bytes());
            refs.push((tag, r));
        }
        for (tag, expected) in &refs {
            assert_eq!(arena.push_interned_blob(tag.as_bytes()), *expected);
        }
        arena.clear();
        assert!(arena.interned_descs.is_empty());
        let after_clear = arena.push_interned_blob(b"highway=cycleway");
        assert_eq!(after_clear.interned_id(), Some(0));
    }

    #[test]
    fn woven_tile_bits_handles_divisor_32_and_80() {
        let mut b32 = WovenTileBits::for_divisor(32);
        assert!(!b32.contains(0));
        assert!(!b32.contains(1023));
        assert!(!b32.contains(5000));
        b32.insert(0);
        b32.insert(1023);
        assert!(b32.contains(0));
        assert!(b32.contains(1023));
        assert!(!b32.contains(512));

        let mut b80 = WovenTileBits::for_divisor(80);
        b80.insert(6399);
        assert!(b80.contains(6399));
        assert!(!b80.contains(6398));
    }

    #[test]
    fn tile_directory_preserves_node_ids_and_lookups() {
        let cell_size = 31_250;
        let (lon_base, lat_base) = (188_000_000, 140_000_000);
        let ids = [5u32, 100, 5_000, 7_000];
        let coords: Vec<RawCoord> = ids
            .iter()
            .map(|&id| brouter_codec::expand_morton(lon_base, lat_base, id))
            .collect();
        let mut arena = GraphArena::new();
        let proxy = arena.get_or_create_hollow(coords[2]);
        assert_eq!(proxy, NodeId(0));

        let mut out = Vec::new();
        arena.weave_tile_nodes(
            cell_size,
            lon_base,
            lat_base,
            &ids,
            &coords,
            &mut out,
        );
        assert_eq!(out, vec![NodeId(1), NodeId(2), NodeId(0), NodeId(3)]);
        for (i, &coord) in coords.iter().enumerate() {
            assert_eq!(arena.node_id(coord), Some(out[i]));
            assert!(!arena.node(out[i]).is_hollow());
        }
        let mut filled = Vec::new();
        arena.fill_woven_tile_node_ids(lon_base, lat_base, &coords, &mut filled);
        assert_eq!(
            filled,
            out.iter().copied().map(Some).collect::<Vec<Option<NodeId>>>()
        );

        // A hollow proxy in an adjacent tile is reused in the same node-id slot order.
        let (nb_lon, nb_lat) = (lon_base + cell_size, lat_base);
        let nb_ids = [10u32, 200];
        let nb_coords: Vec<RawCoord> = nb_ids
            .iter()
            .map(|&id| brouter_codec::expand_morton(nb_lon, nb_lat, id))
            .collect();
        let ext = arena.get_or_create_hollow(nb_coords[1]);
        assert_eq!(ext, NodeId(4));
        let mut nb_out = Vec::new();
        arena.weave_tile_nodes(
            cell_size,
            nb_lon,
            nb_lat,
            &nb_ids,
            &nb_coords,
            &mut nb_out,
        );
        assert_eq!(nb_out, vec![NodeId(5), NodeId(4)]);

        // Clearing keeps tile-directory mode active for the next graph generation.
        arena.clear();
        let mut out2 = Vec::new();
        arena.weave_tile_nodes(
            cell_size,
            lon_base,
            lat_base,
            &ids,
            &coords,
            &mut out2,
        );
        assert_eq!(out2, vec![NodeId(0), NodeId(1), NodeId(2), NodeId(3)]);
    }

    /// Irregular tiles must number nodes exactly like `get_or_create_hollow` does.
    #[test]
    fn irregular_tiles_fall_back_to_the_global_index() {
        let cell_size = 31_250;
        let (lon_base, lat_base) = (188_000_000, 140_000_000);
        let past_east_border =
            brouter_codec::shrink_morton(lon_base, lat_base, {
                RawCoord::new(lon_base + cell_size + 5, lat_base + 7).pack_id()
            });
        let duplicate = vec![5u32, 100, 100, 7_000];
        let mut outside = vec![5u32, 100, past_east_border];
        outside.sort_unstable();
        for ids in [duplicate, outside] {
            let coords: Vec<RawCoord> = ids
                .iter()
                .map(|&id| brouter_codec::expand_morton(lon_base, lat_base, id))
                .collect();
            let mut expected_arena = GraphArena::new();
            let mut arena = GraphArena::new();
            // A border node of the tile is known before the tile itself is woven.
            for a in [&mut expected_arena, &mut arena] {
                a.get_or_create_hollow(coords[2]);
            }
            let expected: Vec<NodeId> = coords
                .iter()
                .map(|&coord| expected_arena.get_or_create_hollow(coord))
                .collect();
            let mut out = Vec::new();
            // Weaving a second time, as after a failed load, must find the same nodes.
            for _ in 0..2 {
                arena.weave_tile_nodes(cell_size, lon_base, lat_base, &ids, &coords, &mut out);
                assert_eq!(out, expected);
            }
            for (&coord, &id) in coords.iter().zip(&expected) {
                assert_eq!(arena.node_id(coord), Some(id));
            }
            arena.clear();
            assert!(!arena.tile_index_failed);
        }

        let ids = [5u32, 100, 7_000];
        let coords = ids.map(|id| brouter_codec::expand_morton(lon_base, lat_base, id));
        let mut arena = GraphArena::new();
        let (mut first, mut again) = (Vec::new(), Vec::new());
        arena.weave_tile_nodes(cell_size, lon_base, lat_base, &ids, &coords, &mut first);
        assert_ne!(arena.tile_cell_size, 0, "a regular tile uses the directory");
        arena.weave_tile_nodes(cell_size, lon_base, lat_base, &ids, &coords, &mut again);
        assert_eq!(first, again);
    }

    #[test]
    fn compact_by_pos_rehash_clear_and_memory_stats() {
        let mut arena = GraphArena::new();
        assert_eq!(arena.memory_stats().total_bytes(), 0);
        assert_eq!(arena.node_id(RawCoord::new(188_000_000, 140_000_000)), None);

        // Insert 5,000 spatially adjacent nodes (crossing multiple power-of-two doublings).
        let mut expected = Vec::with_capacity(5_000);
        for i in 0..5_000i32 {
            let c = RawCoord::new(188_000_000 + (i % 100), 140_000_000 + (i / 100));
            let id = arena.get_or_create_hollow(c);
            assert_eq!(id, NodeId(i as u32));
            // Duplicate insert must return the exact same NodeId without growing `nodes`.
            assert_eq!(arena.get_or_create_hollow(c), id);
            expected.push((c, id));
        }
        assert_eq!(arena.node_count(), 5_000);
        assert!(arena.by_pos.len().is_power_of_two());
        assert!(arena.nodes.len() * 2 <= arena.by_pos.len());
        // 5,000 nodes at <= 0.5 load -> 16,384 slots * 4 B = 65,536 B (~13.1 B/node).
        assert_eq!(arena.by_pos.len(), 16_384);

        for &(c, id) in &expected {
            assert_eq!(arena.node_id(c), Some(id));
        }
        assert_eq!(arena.node_id(RawCoord::new(189_000_000, 141_000_000)), None);

        // Verify memory_stats accounts for by_pos, overflow_blobs, desc_intern, and restrictions.
        let _ = arena.push_interned_blob(b"highway=residential");
        let big = vec![0x42u8; 20_000];
        let _ = arena.push_blob(&big);
        arena.add_restriction(
            NodeId(0),
            TurnRestriction {
                is_positive: false,
                exceptions: 0,
                from_lon: 188_000_000,
                from_lat: 140_000_000,
                to_lon: 188_000_001,
                to_lat: 140_000_000,
            },
        );
        let stats = arena.memory_stats();
        assert_eq!(stats.by_pos_bytes, 16_384 * std::mem::size_of::<u32>());
        assert!(stats.blobs_bytes >= 20_000 + std::mem::size_of::<Box<[u8]>>());
        assert!(stats.intern_bytes > 0);
        assert!(stats.restrictions_bytes >= std::mem::size_of::<TurnRestriction>());
        assert_eq!(
            stats.total_bytes(),
            stats.nodes_bytes
                + stats.links_bytes
                + stats.blobs_bytes
                + stats.by_pos_bytes
                + stats.intern_bytes
                + stats.restrictions_bytes
        );

        // Clear keeps table capacity, wipes all slots to EMPTY_NODE_SLOT, and allows clean reuse.
        let cap_before = arena.by_pos.len();
        arena.clear();
        assert_eq!(arena.node_count(), 0);
        assert_eq!(arena.by_pos.len(), cap_before);
        assert_eq!(arena.node_id(expected[0].0), None);
        let reused = arena.get_or_create_hollow(expected[42].0);
        assert_eq!(reused, NodeId(0));
        assert_eq!(arena.node_id(expected[42].0), Some(NodeId(0)));
        assert_eq!(arena.node_id(expected[0].0), None);
    }
}

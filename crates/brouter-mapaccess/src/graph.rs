//! Arena-backed OSM routing graph, `DirectWeaver`, and `NodesCache`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use brouter_codec::{
    MicroCacheVisitor, TagValueValidator, TagValueWrapper, WaypointMatcher, decode_micro_cache,
};
use brouter_expressions::WayEvaluator;
use brouter_util::{ByteWriter, FastBuildHasher, RawCoord};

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

    #[inline]
    pub const fn is_none(self) -> bool {
        self.0 == NO_BLOB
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
    pub fn new(coord: RawCoord) -> Self {
        Self {
            coord,
            first_link: NO_LINK,
            desc: BlobRef::NONE,
            selev: i16::MIN,
            visit_id: 0,
            flags: 0,
        }
    }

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

    #[inline]
    pub fn elev_meters(&self) -> f64 {
        f64::from(self.selev) / 4.0
    }

    /// Returns the dense interned description ID for O(1) evaluator cache lookup, if interned.
    #[inline]
    pub fn desc_id(&self) -> Option<u32> {
        self.desc.interned_id()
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
    /// Append-only open-addressed linear-probing table of `NodeId` indices (`EMPTY_NODE_SLOT` = empty).
    /// Always empty or power-of-two length, bounded to `<= 0.5` load factor (`nodes.len()` entries).
    /// Avoids duplicating the 8-byte `RawCoord` key already stored in `nodes[slot].coord` (4 B/slot).
    by_pos: Vec<u32>,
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
        GraphMemoryStats {
            nodes_bytes: self.nodes.capacity() * std::mem::size_of::<OsmNode>(),
            links_bytes: self.links.capacity() * std::mem::size_of::<OsmLink>(),
            blobs_bytes: self.blobs.capacity()
                + overflow_bytes
                + self.interned_descs.capacity() * std::mem::size_of::<BlobRef>(),
            by_pos_bytes: self.by_pos.capacity() * std::mem::size_of::<u32>(),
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

    /// Looks up an existing `NodeId` by coordinate without inserting a hollow proxy.
    #[inline]
    pub fn node_id(&self, coord: RawCoord) -> Option<NodeId> {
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

/// Reusable per-tile decoding scratch buffers hoisted onto `NodesCache`.
///
/// Safety invariant: `way_desc_blobs` and `node_desc_blobs` cache unowned raw pointers
/// into the active `decode_micro_cache` decoder tree and MUST be cleared before and after
/// every single tile decode (enforced via `Drop` on both visitors and explicit clears).
#[derive(Debug)]
struct WeaveScratch {
    direct_node_ids: Vec<NodeId>,
    match_node_ids: Vec<Option<NodeId>>,
    geom_writer: ByteWriter,
    trans_scratch: Vec<TransferNode>,
    way_desc_blobs: HashMap<usize, BlobRef, FastBuildHasher>,
    node_desc_blobs: HashMap<usize, BlobRef, FastBuildHasher>,
}

impl WeaveScratch {
    fn new() -> Self {
        Self {
            direct_node_ids: Vec::new(),
            match_node_ids: Vec::new(),
            geom_writer: ByteWriter::with_capacity(128),
            trans_scratch: Vec::new(),
            way_desc_blobs: HashMap::default(),
            node_desc_blobs: HashMap::default(),
        }
    }

    fn clear_decode_state(&mut self) {
        self.direct_node_ids.clear();
        self.match_node_ids.clear();
        self.geom_writer.clear();
        self.trans_scratch.clear();
        self.way_desc_blobs.clear();
        self.node_desc_blobs.clear();
    }
}

struct DirectWeaveVisitor<'a> {
    arena: &'a mut GraphArena,
    scratch: &'a mut WeaveScratch,
    unresolved_reverse: &'a mut Vec<RawCoord>,
}

impl Drop for DirectWeaveVisitor<'_> {
    fn drop(&mut self) {
        self.scratch.clear_decode_state();
    }
}

impl MicroCacheVisitor for DirectWeaveVisitor<'_> {
    fn on_header(&mut self, _faid: &[u32], coords: &[RawCoord], _net_data_size: usize) {
        self.scratch.direct_node_ids.clear();
        self.scratch.direct_node_ids.reserve(coords.len());
        for &coord in coords {
            let nid = self.arena.get_or_create_hollow(coord);
            let node = self.arena.node_mut(nid);
            if node.is_hollow() {
                node.set_hollow(false);
                node.visit_id = 1;
            }
            self.scratch.direct_node_ids.push(nid);
        }
    }

    fn on_restriction(
        &mut self,
        n: usize,
        exceptions: i16,
        is_positive: bool,
        from_lon: i32,
        from_lat: i32,
        to_lon: i32,
        to_lat: i32,
    ) {
        self.arena.add_restriction(
            self.scratch.direct_node_ids[n],
            TurnRestriction {
                exceptions,
                is_positive,
                from_lon,
                from_lat,
                to_lon,
                to_lat,
            },
        );
    }

    fn on_node_meta(&mut self, n: usize, selev: i16, node_tags: Option<&TagValueWrapper>) {
        let nid = self.scratch.direct_node_ids[n];
        let node_blob = match node_tags {
            Some(w) => *self
                .scratch
                .node_desc_blobs
                .entry(w.data.as_ptr() as usize)
                .or_insert_with(|| self.arena.push_interned_blob(&w.data)),
            None => BlobRef::NONE,
        };
        self.arena.node_mut(nid).selev = selev;
        self.arena.set_node_description(nid, node_blob);
    }

    fn on_link_start(
        &mut self,
        _n: usize,
        _target_idx: usize,
        _is_reverse: bool,
        _dlon: i32,
        _dlat: i32,
        _way_tags: Option<&TagValueWrapper>,
    ) {
        self.scratch.geom_writer.clear();
    }

    fn on_transfer_node(
        &mut self,
        dlon: i32,
        dlat: i32,
        ele_diff: i32,
        way_tags: Option<&TagValueWrapper>,
    ) {
        if way_tags.is_some() {
            self.scratch.geom_writer.write_var_i32(dlon);
            self.scratch.geom_writer.write_var_i32(dlat);
            self.scratch.geom_writer.write_var_i32(ele_diff);
        }
    }

    fn on_reverse_match(
        &mut self,
        n: usize,
        link_coord: RawCoord,
        way_tags: &TagValueWrapper,
        use_as_start: bool,
        m: &mut dyn WaypointMatcher,
    ) {
        let nid = self.scratch.direct_node_ids[n];
        let _ = match_reverse_link(
            self.arena,
            nid,
            link_coord,
            &way_tags.data,
            use_as_start,
            &mut self.scratch.trans_scratch,
            self.unresolved_reverse,
            m,
        );
    }

    fn on_link_end(
        &mut self,
        n: usize,
        target_idx: usize,
        is_reverse: bool,
        link_coord: RawCoord,
        way_tags: Option<&TagValueWrapper>,
    ) {
        if let Some(wt) = way_tags {
            let nid = self.scratch.direct_node_ids[n];
            let geometry = if !self.scratch.geom_writer.is_empty() {
                self.arena.push_blob(self.scratch.geom_writer.as_slice())
            } else {
                BlobRef::NONE
            };
            let desc = *self
                .scratch
                .way_desc_blobs
                .entry(wt.data.as_ptr() as usize)
                .or_insert_with(|| self.arena.push_interned_blob(&wt.data));

            if target_idx != n {
                let target_nid = self.scratch.direct_node_ids[target_idx];
                self.arena
                    .push_link_blobs(nid, target_nid, is_reverse, desc, geometry);
            } else {
                self.arena
                    .add_external_link_blobs(nid, link_coord, is_reverse, desc, geometry);
                self.arena.node_mut(nid).visit_id = 1;
            }
        }
    }
}

struct MatchOnlyVisitor<'a> {
    arena: &'a GraphArena,
    scratch: &'a mut WeaveScratch,
    unresolved_reverse: &'a mut Vec<RawCoord>,
}

impl Drop for MatchOnlyVisitor<'_> {
    fn drop(&mut self) {
        self.scratch.clear_decode_state();
    }
}

impl MicroCacheVisitor for MatchOnlyVisitor<'_> {
    fn on_header(&mut self, _: &[u32], coords: &[RawCoord], _: usize) {
        self.scratch.match_node_ids.clear();
        self.scratch.match_node_ids.reserve(coords.len());
        for &c in coords {
            self.scratch.match_node_ids.push(self.arena.node_id(c));
        }
    }
    fn on_restriction(&mut self, _: usize, _: i16, _: bool, _: i32, _: i32, _: i32, _: i32) {}
    fn on_node_meta(&mut self, _: usize, _: i16, _: Option<&TagValueWrapper>) {}
    fn on_link_start(&mut self, _: usize, _: usize, _: bool, _: i32, _: i32, _: Option<&TagValueWrapper>) {}
    fn on_transfer_node(&mut self, _: i32, _: i32, _: i32, _: Option<&TagValueWrapper>) {}
    fn on_reverse_match(
        &mut self,
        n: usize,
        link_coord: RawCoord,
        way_tags: &TagValueWrapper,
        use_as_start: bool,
        m: &mut dyn WaypointMatcher,
    ) {
        let Some(nid) = self.scratch.match_node_ids.get(n).copied().flatten() else {
            self.unresolved_reverse.push(link_coord);
            return;
        };
        let _ = match_reverse_link(
            self.arena,
            nid,
            link_coord,
            &way_tags.data,
            use_as_start,
            &mut self.scratch.trans_scratch,
            self.unresolved_reverse,
            m,
        );
    }
    fn on_link_end(&mut self, _: usize, _: usize, _: bool, _: RawCoord, _: Option<&TagValueWrapper>) {}
}

/// Decodes a statistically compressed `.rd5` micro-cache directly into `GraphArena`
/// (idiomatic Rust port of `btools.mapaccess.DirectWeaver`).
pub fn direct_weave(
    encoded: &[u8],
    lon_idx: i32,
    lat_idx: i32,
    divisor: i32,
    arena: &mut GraphArena,
    way_validator: Option<&mut dyn TagValueValidator>,
    waypoint_matcher: Option<&mut dyn WaypointMatcher>,
) -> Result<usize> {
    let mut scratch = WeaveScratch::new();
    let mut unresolved = Vec::new();
    direct_weave_with_scratch(
        encoded,
        lon_idx,
        lat_idx,
        divisor,
        arena,
        &mut scratch,
        &mut unresolved,
        way_validator,
        waypoint_matcher,
    )
}

#[allow(clippy::too_many_arguments)]
fn direct_weave_with_scratch(
    encoded: &[u8],
    lon_idx: i32,
    lat_idx: i32,
    divisor: i32,
    arena: &mut GraphArena,
    scratch: &mut WeaveScratch,
    unresolved_reverse: &mut Vec<RawCoord>,
    way_validator: Option<&mut dyn TagValueValidator>,
    waypoint_matcher: Option<&mut dyn WaypointMatcher>,
) -> Result<usize> {
    scratch.clear_decode_state();
    unresolved_reverse.clear();
    if encoded.is_empty() {
        return Ok(0);
    }
    let mut visitor = DirectWeaveVisitor {
        arena,
        scratch,
        unresolved_reverse,
    };
    decode_micro_cache(
        encoded,
        lon_idx,
        lat_idx,
        divisor,
        way_validator,
        waypoint_matcher,
        &mut visitor,
    )
    .map_err(Into::into)
}

#[derive(Debug)]
struct CachedOsmFile {
    file: Arc<OsmFile>,
    canonical_name: String,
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
            weave_scratch: WeaveScratch::new(),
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
            self.weave_scratch = WeaveScratch::new();
        } else {
            self.arena.clear();
            self.woven_tiles.clear();
            self.weave_scratch.clear_decode_state();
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

    /// Loads and weaves the 1/32° tile containing `(ilon, ilat)` into `self.arena` if not yet woven.
    pub fn load_tile_for(
        &mut self,
        ilon: i32,
        ilat: i32,
        way_eval: &mut WayEvaluator,
        matcher: Option<&mut dyn WaypointMatcher>,
        force_rematch: bool,
    ) -> Result<bool> {
        self.load_tile_for_inner(ilon, ilat, way_eval, matcher, force_rematch, true)
    }

    fn load_tile_for_inner(
        &mut self,
        ilon: i32,
        ilat: i32,
        way_eval: &mut WayEvaluator,
        mut matcher: Option<&mut dyn WaypointMatcher>,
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

        let osmf = Arc::clone(&self.osm_files.get(&(lon_degree, lat_degree)).unwrap().file);
        let Some(payload) = self.source.read_verified_sub_tile(&osmf, sub_idx)? else {
            self.mark_woven(lon_degree, lat_degree, sub_idx, divisor);
            return Ok(true);
        };

        way_eval.set_decode_forbidden(self.detailed);
        let mut unresolved_reverse: Vec<RawCoord> = Vec::new();
        if was_woven {
            // Already woven; run waypoint matcher pass over tile while resolving reverse geometry from arena
            self.weave_scratch.clear_decode_state();
            let mut visitor = MatchOnlyVisitor {
                arena: &self.arena,
                scratch: &mut self.weave_scratch,
                unresolved_reverse: &mut unresolved_reverse,
            };
            let _ = decode_micro_cache(
                &payload,
                lon_idx,
                lat_idx,
                divisor,
                Some(way_eval as &mut dyn TagValueValidator),
                matcher.as_mut().map(|m| &mut **m as &mut dyn WaypointMatcher),
                &mut visitor,
            )?;
        } else {
            let _ = direct_weave_with_scratch(
                &payload,
                lon_idx,
                lat_idx,
                divisor,
                &mut self.arena,
                &mut self.weave_scratch,
                &mut unresolved_reverse,
                Some(way_eval as &mut dyn TagValueValidator),
                matcher.as_mut().map(|m| &mut **m as &mut dyn WaypointMatcher),
            )?;
            self.mark_woven(lon_degree, lat_degree, sub_idx, divisor);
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
            for (idx, &wp) in wp_coords.iter().enumerate() {
                if !needs_snap[idx] {
                    continue;
                }
                let mut visited = HashSet::new();
                self.preload_position(idx, wp, 12_500, 1, false, way_eval, &mut matcher, &mut visited)?;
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
        visited: &mut HashSet<(i32, i32)>,
    ) -> Result<()> {
        let cell_size = 1_000_000 / 32;
        let clon = c.ilon.rem_euclid(360_000_000);
        let clat = c.ilat.clamp(0, 179_999_999);
        let center_key = (clon / cell_size, clat / cell_size);
        if visited.insert(center_key) {
            self.first_file_access_failed = false;
            self.first_file_access_name = None;
            self.load_tile_for(clon, clat, way_eval, Some(matcher), true)?;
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
                            self.load_tile_for(lon, lat, way_eval, Some(matcher), true)?;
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

    pub fn elevation_type(&self, ilon: i32, ilat: i32) -> u8 {
        let key = (ilon / 1_000_000, ilat / 1_000_000);
        self.osm_files
            .get(&key)
            .map_or(3, |entry| entry.file.elevation_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingMatcher {
        transfers: Vec<(i32, i32)>,
    }

    impl WaypointMatcher for RecordingMatcher {
        fn start(&mut self, _: i32, _: i32, _: i32, _: i32, _: bool) -> bool {
            true
        }
        fn transfer_node(&mut self, ilon: i32, ilat: i32) {
            self.transfers.push((ilon, ilat));
        }
        fn end(&mut self) {}
        fn has_match(&self, _: i32, _: i32) -> bool {
            !self.transfers.is_empty()
        }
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

        let mut gw = ByteWriter::new();
        // Stored forward from n_target -> n0 (so relative to c_target: -500, +250)
        gw.write_var_i32(-500);
        gw.write_var_i32(250);
        gw.write_var_i32(0);
        let geom_blob = arena.push_blob(gw.as_slice());

        // First push the reverse link (n_target -> n0) with geometry, then push another link so
        // `first_link_id()` points to `n_other` rather than `n_target`.
        arena.push_link_blobs(n0, n_target, true, BlobRef::NONE, geom_blob);
        arena.push_link_blobs(n0, n_other, false, BlobRef::NONE, BlobRef::NONE);

        let mut scratch = WeaveScratch::new();
        scratch.direct_node_ids.push(n0);
        let mut unresolved = Vec::new();
        let mut matcher = RecordingMatcher {
            transfers: Vec::new(),
        };
        let dummy_tags = TagValueWrapper {
            data: Arc::from([]),
            access_type: brouter_codec::AccessType::Normal,
        };
        {
            let mut visitor = DirectWeaveVisitor {
                arena: &mut arena,
                scratch: &mut scratch,
                unresolved_reverse: &mut unresolved,
            };
            visitor.on_reverse_match(0, c_target, &dummy_tags, true, &mut matcher);
        }
        assert_eq!(matcher.transfers, vec![(188_000_500, 140_000_250)]);
        assert!(scratch.way_desc_blobs.is_empty());
        assert!(scratch.node_desc_blobs.is_empty());
        assert!(scratch.direct_node_ids.is_empty());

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
            rematch.on_reverse_match(0, c_target, &dummy_tags, true, &mut rematch_rec);
        }
        assert_eq!(rematch_rec.transfers, vec![(188_000_500, 140_000_250)]);

        // Unresolved reverse placeholder (desc=NONE, geom=NONE) must not feed matcher (no chord)
        let c_unloaded = RawCoord::new(188_002_000, 140_000_000);
        let n_unloaded = arena.get_or_create_hollow(c_unloaded);
        arena.push_link_blobs(n0, n_unloaded, true, BlobRef::NONE, BlobRef::NONE);
        scratch.match_node_ids.push(Some(n0));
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
            rematch_unresolved.on_reverse_match(
                0,
                c_unloaded,
                &dummy_tags,
                true,
                &mut unresolved_rec,
            );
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

//! Arena-backed OSM routing graph, `DirectWeaver`, and `NodesCache`.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use brouter_codec::{
    AccessType, NoisyDiffDecoder, StatBitReader, TagValueDecoder, TagValueValidator,
    WaypointMatcher,
};
use brouter_expressions::WayEvaluator;
use brouter_util::{ByteWriter, RawCoord};

use crate::error::{MapAccessError, Result};
use crate::geometry::{TransferNode, decode_geometry};
use crate::osm_file::OsmFile;
use crate::source::{SegmentSource, segment_base_name};
use crate::turn_restriction::TurnRestriction;
use crate::waypoint::{MatchedWaypoint, NodePairSet, WaypointMatcherImpl, WaypointType};

const RETRY_RANGE: f64 = 250.0;
const MAX_DYNAMIC_CATCHES: i32 = 20;

/// Sentinel for absent `LinkId` stored in compact `u32` slots.
pub const NO_LINK: u32 = u32::MAX;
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

/// Fast non-cryptographic integer hasher for trusted internal `u64` / `u32` graph keys.
#[derive(Debug, Default, Clone, Copy)]
struct FastIntBuildHasher;

#[derive(Default)]
struct FastIntHasher {
    state: u64,
}

impl Hasher for FastIntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // SplitMix64 finalizer mixes upper (lon) and lower (lat) 32-bit halves uniformly
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = self
                .state
                .rotate_left(5)
                .bitxor(u64::from(b))
                .wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.state = (self.state ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = (self.state ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

trait BitXorExt {
    fn bitxor(self, rhs: Self) -> Self;
}

impl BitXorExt for u64 {
    #[inline]
    fn bitxor(self, rhs: Self) -> Self {
        self ^ rhs
    }
}

impl BuildHasher for FastIntBuildHasher {
    type Hasher = FastIntHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIntHasher { state: 0 }
    }
}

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

/// Snapshot of heap memory held by a [`GraphArena`], useful for diagnostics and regression tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GraphMemoryStats {
    pub nodes_bytes: usize,
    pub links_bytes: usize,
    pub blobs_bytes: usize,
    pub by_pos_bytes: usize,
    pub intern_bytes: usize,
}

impl GraphMemoryStats {
    #[inline]
    pub const fn total_bytes(&self) -> usize {
        self.nodes_bytes + self.links_bytes + self.blobs_bytes + self.by_pos_bytes + self.intern_bytes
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
    by_pos: HashMap<u64, NodeId, FastIntBuildHasher>,
    restrictions: HashMap<NodeId, Vec<TurnRestriction>, FastIntBuildHasher>,
    desc_intern: HashMap<u64, u32, FastIntBuildHasher>,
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
            by_pos: HashMap::default(),
            restrictions: HashMap::default(),
            desc_intern: HashMap::default(),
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
        self.by_pos.clear();
        self.restrictions.clear();
        self.desc_intern.clear();
    }

    /// Returns approximate allocated heap bytes across the arena's primary buffers.
    pub fn memory_stats(&self) -> GraphMemoryStats {
        let overflow_bytes: usize = self.overflow_blobs.iter().map(|b| b.len()).sum();
        GraphMemoryStats {
            nodes_bytes: self.nodes.capacity() * std::mem::size_of::<OsmNode>(),
            links_bytes: self.links.capacity() * std::mem::size_of::<OsmLink>(),
            blobs_bytes: self.blobs.capacity()
                + overflow_bytes
                + self.interned_descs.capacity() * std::mem::size_of::<BlobRef>(),
            by_pos_bytes: self.by_pos.capacity()
                * (std::mem::size_of::<u64>() + std::mem::size_of::<NodeId>() + 1),
            intern_bytes: self.desc_intern.capacity()
                * (std::mem::size_of::<u64>() + std::mem::size_of::<u32>() + 1),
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

    #[inline]
    pub fn link_mut(&mut self, id: LinkId) -> &mut OsmLink {
        &mut self.links[id.0 as usize]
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
        let h = hash_bytes_64(data);
        if let Some(&id) = self.desc_intern.get(&h)
            && let Some(&raw_ref) = self.interned_descs.get(id as usize)
            && self.resolve_raw_blob(raw_ref) == Some(data)
        {
            return BlobRef(INTERNED_BLOB_BIT | id);
        }
        let raw_ref = self.push_blob(data);
        let id = self.interned_descs.len() as u32;
        if id <= BLOB_PAYLOAD_MASK {
            self.interned_descs.push(raw_ref);
            self.desc_intern.entry(h).or_insert(id);
            BlobRef(INTERNED_BLOB_BIT | id)
        } else {
            raw_ref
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
    pub fn get_by_coord(&self, coord: RawCoord) -> Option<NodeId> {
        self.by_pos.get(&coord.pack_id()).copied()
    }

    #[inline]
    pub fn get_by_id64(&self, id64: u64) -> Option<NodeId> {
        self.by_pos.get(&id64).copied()
    }

    /// Returns an existing `NodeId` for `coord`, or inserts a new hollow proxy node.
    pub fn get_or_create_hollow(&mut self, coord: RawCoord) -> NodeId {
        let key = coord.pack_id();
        if let Some(&id) = self.by_pos.get(&key) {
            return id;
        }
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(OsmNode::new_hollow(coord));
        self.by_pos.insert(key, id);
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

    /// Convenience wrapper accepting optional byte slices (used by tests & synthetic graphs).
    pub fn push_link(
        &mut self,
        source: NodeId,
        target: NodeId,
        is_reverse: bool,
        description: Option<Arc<[u8]>>,
        geometry: Option<Arc<[u8]>>,
    ) -> LinkId {
        let desc = description
            .as_deref()
            .map_or(BlobRef::NONE, |b| self.push_blob(b));
        let geom = geometry
            .as_deref()
            .map_or(BlobRef::NONE, |b| self.push_blob(b));
        self.push_link_blobs(source, target, is_reverse, desc, geom)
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

/// Decodes a statistically compressed `.rd5` micro-cache directly into `GraphArena`
/// (idiomatic Rust port of `btools.mapaccess.DirectWeaver`).
pub fn direct_weave(
    encoded: &[u8],
    lon_idx: i32,
    lat_idx: i32,
    divisor: i32,
    arena: &mut GraphArena,
    mut way_validator: Option<&mut dyn TagValueValidator>,
    mut waypoint_matcher: Option<&mut dyn WaypointMatcher>,
) -> Result<usize> {
    if encoded.is_empty() {
        return Ok(0);
    }
    let cell_size = 1_000_000 / divisor;
    let lon_base = lon_idx * cell_size;
    let lat_base = lat_idx * cell_size;

    let mut bc = StatBitReader::new(encoded);
    let way_tag_coder = TagValueDecoder::from_reader(
        bc.inner_mut(),
        way_validator.as_deref_mut().map(|v| v as &mut dyn TagValueValidator),
    );
    let node_tag_coder = TagValueDecoder::from_reader(bc.inner_mut(), None);
    let node_idx_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let node_ele_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let ext_lon_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let ext_lat_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let trans_ele_diff = NoisyDiffDecoder::from_reader(&mut bc)?;

    let size = bc.decode_noisy_number(5) as usize;
    let mut faid = vec![0u32; size];
    bc.decode_sorted_array(&mut faid, 29);

    let mut node_ids = Vec::with_capacity(size);
    for &id32 in &faid {
        let coord = expand_morton(lon_base, lat_base, id32);
        let nid = arena.get_or_create_hollow(coord);
        let node = arena.node_mut(nid);
        if node.is_hollow() {
            node.set_hollow(false);
            node.visit_id = 1;
        }
        node_ids.push(nid);
    }

    let _net_data_size = bc.decode_noisy_number(10);
    let mut geom_writer = ByteWriter::with_capacity(128);
    let mut trans_scratch: Vec<TransferNode> = Vec::new();
    let mut way_desc_blobs: HashMap<usize, BlobRef, FastIntBuildHasher> = HashMap::default();
    let mut node_desc_blobs: HashMap<usize, BlobRef, FastIntBuildHasher> = HashMap::default();
    let mut selev: i32 = 0;

    for n in 0..size {
        let nid = node_ids[n];
        let coord = arena.node(nid).coord;
        let ilon = coord.ilon;
        let ilat = coord.ilat;

        let mut tr_exceptions: i16 = 0;
        loop {
            let feature_id = bc.decode_var_bits();
            if feature_id == 0 {
                break;
            }
            if feature_id == 13 {
                // empty delta node
                break;
            }
            let bit_size = bc.decode_noisy_number(5);
            if feature_id == 2 {
                tr_exceptions = bc.decode_bounded(1023) as i16;
            } else if feature_id == 1 {
                let tr = TurnRestriction {
                    exceptions: tr_exceptions,
                    is_positive: bc.decode_bit(),
                    from_lon: ilon + bc.decode_noisy_diff(10),
                    from_lat: ilat + bc.decode_noisy_diff(10),
                    to_lon: ilon + bc.decode_noisy_diff(10),
                    to_lat: ilat + bc.decode_noisy_diff(10),
                };
                tr_exceptions = 0;
                arena.add_restriction(nid, tr);
            } else {
                for _ in 0..bit_size {
                    bc.decode_bit();
                }
            }
        }

        selev = selev.wrapping_add(node_ele_diff.decode_signed(&mut bc));
        let node_tags = node_tag_coder.decode_tag_value_set(bc.inner_mut());
        let node_blob = match node_tags {
            Some(w) => {
                let ptr_key = w.data.as_ptr() as usize;
                *node_desc_blobs
                    .entry(ptr_key)
                    .or_insert_with(|| arena.push_interned_blob(&w.data))
            }
            None => BlobRef::NONE,
        };
        arena.node_mut(nid).selev = selev as i16;
        arena.set_node_description(nid, node_blob);

        let links = bc.decode_noisy_number(1);
        for _ in 0..links {
            let diff = node_idx_diff.decode_signed(&mut bc);
            let target_idx_signed = n as i64 + i64::from(diff);
            if target_idx_signed < 0 || target_idx_signed >= size as i64 {
                return Err(MapAccessError::CorruptFile {
                    file: "micro-cache".into(),
                    detail: format!("internal node index out of range: {target_idx_signed}"),
                });
            }
            let target_idx = target_idx_signed as usize;

            let (is_reverse, mut dlon_remaining, mut dlat_remaining) = if target_idx != n {
                let tc = arena.node(node_ids[target_idx]).coord;
                (false, tc.ilon - ilon, tc.ilat - ilat)
            } else {
                let rev = bc.decode_bit();
                let dlon = ext_lon_diff.decode_signed(&mut bc);
                let dlat = ext_lat_diff.decode_signed(&mut bc);
                (rev, dlon, dlat)
            };

            let way_tags = way_tag_coder.decode_tag_value_set(bc.inner_mut());
            let link_coord = RawCoord::new(ilon + dlon_remaining, ilat + dlat_remaining);
            geom_writer.clear();

            let matchable = way_tags.is_some_and(|w| w.access_type >= AccessType::Normal);

            if !is_reverse {
                let mut active_matcher = false;
                if matchable
                    && let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut()) {
                        let use_as_start = match way_validator.as_deref_mut() {
                            Some(v) => v.check_start_way(&wt.data),
                            None => true,
                        };
                        if m.start(ilon, ilat, link_coord.ilon, link_coord.ilat, use_as_start) {
                            active_matcher = true;
                        }
                    }

                let trans_count = bc.decode_var_bits() as usize;
                let mut count = (trans_count + 1) as i32;
                for _ in 0..trans_count {
                    let dlon = bc.decode_predicted_value(dlon_remaining / count);
                    let dlat = bc.decode_predicted_value(dlat_remaining / count);
                    dlon_remaining -= dlon;
                    dlat_remaining -= dlat;
                    count -= 1;
                    let ele_diff = trans_ele_diff.decode_signed(&mut bc);

                    if way_tags.is_some() {
                        geom_writer.write_var_i32(dlon);
                        geom_writer.write_var_i32(dlat);
                        geom_writer.write_var_i32(ele_diff);
                    }
                    if active_matcher
                        && let Some(m) = waypoint_matcher.as_deref_mut() {
                            m.transfer_node(
                                link_coord.ilon - dlon_remaining,
                                link_coord.ilat - dlat_remaining,
                            );
                        }
                }
                if active_matcher
                    && let Some(m) = waypoint_matcher.as_deref_mut() {
                        m.end();
                    }
            } else if matchable
                && let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut()) {
                    let use_as_start = match way_validator.as_deref_mut() {
                        Some(v) => v.check_start_way(&wt.data),
                        None => true,
                    };
                    if m.start(ilon, ilat, link_coord.ilon, link_coord.ilat, use_as_start) {
                        // Match existing forward geometry if already linked
                        if let Some(lid) = arena.node(nid).first_link_id() {
                            let link = arena.link(lid);
                            let t = link.target(nid);
                            if arena.node(t).coord == link_coord
                                && let Some(geom) = arena.link_geometry(link) {
                                    let _ = decode_geometry(
                                        geom,
                                        coord,
                                        arena.node(nid).selev,
                                        link_coord,
                                        arena.node(t).selev,
                                        true,
                                        &mut trans_scratch,
                                    );
                                    for tn in &trans_scratch {
                                        m.transfer_node(tn.coord.ilon, tn.coord.ilat);
                                    }
                                }
                        }
                        m.end();
                    }
                }

            if let Some(wt) = way_tags {
                let geometry = if !geom_writer.is_empty() {
                    arena.push_blob(geom_writer.as_slice())
                } else {
                    BlobRef::NONE
                };
                let ptr_key = wt.data.as_ptr() as usize;
                let desc = *way_desc_blobs
                    .entry(ptr_key)
                    .or_insert_with(|| arena.push_interned_blob(&wt.data));

                if target_idx != n {
                    let target_nid = node_ids[target_idx];
                    arena.push_link_blobs(nid, target_nid, is_reverse, desc, geometry);
                } else {
                    arena.add_external_link_blobs(nid, link_coord, is_reverse, desc, geometry);
                    arena.node_mut(nid).visit_id = 1;
                }
            }
        }
    }

    Ok(size)
}

#[inline]
fn expand_morton(lon_base: i32, lat_base: i32, mut id32: u32) -> RawCoord {
    let mut dlon = 0i32;
    let mut dlat = 0i32;
    let mut bm = 1i32;
    while bm < 0x8000 {
        if (id32 & 1) != 0 {
            dlon |= bm;
        }
        if (id32 & 2) != 0 {
            dlat |= bm;
        }
        id32 >>= 2;
        bm <<= 1;
    }
    RawCoord::new(lon_base + dlon, lat_base + dlat)
}

/// High-level node & tile cache managing `.rd5` files and lazy tile weaving into `GraphArena`.
#[derive(Debug)]
pub struct NodesCache {
    source: Arc<dyn SegmentSource>,
    lookup_version: i16,
    osm_files: HashMap<(i32, i32), Arc<OsmFile>>,
    woven_tiles: HashSet<(i32, i32, usize)>,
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
            osm_files: HashMap::new(),
            woven_tiles: HashSet::new(),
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
            self.woven_tiles = HashSet::new();
        } else {
            self.arena.clear();
            self.woven_tiles.clear();
        }
        self.first_file_access_failed = false;
        self.first_file_access_name = None;
    }

    fn ensure_osm_file(&mut self, lon_degree: i32, lat_degree: i32) -> Result<&OsmFile> {
        let key = (lon_degree, lat_degree);
        let base = segment_base_name(lon_degree, lat_degree);
        if !self.osm_files.contains_key(&key) {
            let osmf = match self.source.open_osm_file(
                lon_degree,
                lat_degree,
                Some(self.lookup_version),
            )? {
                Some(osmf) => osmf,
                None => Arc::new(OsmFile::empty(lon_degree, lat_degree)),
            };
            self.osm_files.insert(key, osmf);
        }
        let osmf = self.osm_files.get(&key).unwrap();
        if self.first_file_access_name.is_none() {
            self.first_file_access_name = Some(format!("{base}.rd5"));
            self.first_file_access_failed = osmf.filename.is_none();
        }
        Ok(osmf.as_ref())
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
        let tile_key = (lon_degree, lat_degree, sub_idx);

        if self.woven_tiles.contains(&tile_key) && !force_rematch {
            return Ok(true);
        }

        let osmf = Arc::clone(self.osm_files.get(&(lon_degree, lat_degree)).unwrap());
        let Some(payload) = self.source.read_verified_sub_tile(&osmf, sub_idx)? else {
            self.woven_tiles.insert(tile_key);
            return Ok(true);
        };

        way_eval.set_decode_forbidden(self.detailed);
        if self.woven_tiles.contains(&tile_key) {
            // Already woven; only run waypoint matcher pass over decoded micro-cache
            let _ = brouter_codec::MicroCache::decode(
                &payload,
                lon_idx,
                lat_idx,
                divisor,
                Some(way_eval as &mut dyn TagValueValidator),
                matcher,
            )?;
        } else {
            direct_weave(
                &payload,
                lon_idx,
                lat_idx,
                divisor,
                &mut self.arena,
                Some(way_eval as &mut dyn TagValueValidator),
                matcher,
            )?;
            self.woven_tiles.insert(tile_key);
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

    /// Ensures all link targets of `node_id` are non-hollow (zero allocations on fast path).
    pub fn expand_hollow_targets(
        &mut self,
        node_id: NodeId,
        way_eval: &mut WayEvaluator,
    ) -> Result<()> {
        if !self
            .arena
            .links_of(node_id)
            .any(|(_, _, t, _)| self.arena.node(t).is_hollow())
        {
            return Ok(());
        }
        let targets: Vec<NodeId> = self
            .arena
            .links_of(node_id)
            .filter_map(|(_, _, t, _)| self.arena.node(t).is_hollow().then_some(t))
            .collect();
        for t in targets {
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
        let wp_coords: Vec<RawCoord> = waypoints.iter().map(|w| w.waypoint).collect();
        let use_dynamic = max_distance < 0.0;

        {
            let mut matcher = WaypointMatcherImpl::new(waypoints, max_distance, island_pairs);
            for (idx, &wp) in wp_coords.iter().enumerate() {
                let mut visited = HashSet::new();
                self.preload_position(wp, 12_500, 1, false, way_eval, &mut matcher, &mut visited)?;
                if matcher.needs_retry(idx, RETRY_RANGE) {
                    let cell_size = 1_000_000 / 32;
                    let max_scale = if use_dynamic { MAX_DYNAMIC_CATCHES } else { 2 };
                    self.preload_position(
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

        let len = waypoints.len();
        for i in 0..len {
            let prev_direct = i > 0 && waypoints[i - 1].wpt_type == WaypointType::Direct;
            if waypoints[i].crosspoint.is_none() {
                if len > 1 && i == len - 1 && prev_direct {
                    waypoints[i].crosspoint = Some(waypoints[i].waypoint);
                    waypoints[i].wpt_type = WaypointType::Direct;
                } else {
                    return Ok(false);
                }
            }
            if len > 1 && i == len - 1 && prev_direct {
                waypoints[i].crosspoint = Some(waypoints[i].waypoint);
                waypoints[i].wpt_type = WaypointType::Direct;
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn preload_position(
        &mut self,
        c: RawCoord,
        d: i32,
        max_scale: i32,
        use_dynamic_range: bool,
        way_eval: &mut WayEvaluator,
        matcher: &mut WaypointMatcherImpl<'_>,
        visited: &mut HashSet<(i32, i32)>,
    ) -> Result<()> {
        self.first_file_access_failed = false;
        self.first_file_access_name = None;
        let center_key = (c.ilon / (1_000_000 / 32), c.ilat / (1_000_000 / 32));
        if visited.insert(center_key) {
            self.load_tile_for(c.ilon, c.ilat, way_eval, Some(matcher), true)?;
        }
        if self.first_file_access_failed {
            return Err(MapAccessError::DatafileNotFound(
                self.first_file_access_name
                    .clone()
                    .unwrap_or_else(|| "unknown.rd5".into()),
            ));
        }
        let mut scale = 1;
        while scale < max_scale {
            for idx_lat in -scale..=scale {
                for idx_lon in -scale..=scale {
                    if idx_lon != 0 || idx_lat != 0 {
                        let lon = c.ilon + d * idx_lon;
                        let lat = c.ilat + d * idx_lat;
                        let key = (lon / (1_000_000 / 32), lat / (1_000_000 / 32));
                        if visited.insert(key) {
                            self.load_tile_for(lon, lat, way_eval, Some(matcher), true)?;
                        }
                    }
                }
            }
            if use_dynamic_range && matcher.has_match(c.ilon, c.ilat) {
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
            .map_or(3, |osmf| osmf.elevation_type)
    }
}

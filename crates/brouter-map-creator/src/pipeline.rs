//! End-to-end OSM `.pbf` + DEM (`.bef`/`.hgt`) -> `.rd5` segment compiler
//! matching `OsmCutter`, `RelationMerger`, `WayCutter5`, `PosUnifier`, and `WayLinker`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use brouter_codec::{MicroCache, MicroCacheBuilder};
use brouter_expressions::{CompiledProfile, LookupMetadata, LookupTable, WayEvaluator};
use brouter_mapaccess::rd5_diff::write_rd5_container_with_minor;
use brouter_mapaccess::segment_base_name;
use brouter_util::{ByteArrayUnifier, ByteWriter, FastBuildHasher, RawCoord};
use tracing::{info, warn};

use crate::dp_filter::{DpPoint, dp_filter_with_stack};
use crate::elevation::{ElevationProvider, ElevationRaster, RasterKey};
use crate::error::{MapCreatorError, Result};
use crate::pbf::{
    ParsedRelation, PbfPass1Visitor, PbfPass2Visitor, parse_pbf_file_pass1, parse_pbf_file_pass2,
};

// Shared between RawWay::flags and LinkerNode::bits so bridge/tunnel bits OR directly.
const NO_BRIDGE_BIT: u8 = 1;
const NO_TUNNEL_BIT: u8 = 2;
// RawWay::flags only:
const WAY_RELATION_MODIFIED_BIT: u8 = 4;
// LinkerNode::bits only:
const BORDER_BIT: u8 = 4;
const HAS_RESTRICTIONS_BIT: u8 = 8;
const ANY_WAY_BIT: u8 = 16;
const MULTI_WAY_BIT: u8 = 32;
const DP_SURVIVOR_BIT: u8 = 64;
const HAS_DESC_BIT: u8 = 128;

const RESTR_POSITIVE_BIT: u8 = 1;
const RESTR_VALID_KIND_BIT: u8 = 2;

const DIVISOR: i32 = 32;
const CELL_SIZE: i32 = 1_000_000 / DIVISOR;

/// Configuration for building `.rd5` routing segments from an OSM `.pbf` extract.
#[derive(Debug, Clone)]
pub struct MapCreatorConfig {
    pub pbf_path: PathBuf,
    pub lookups_path: PathBuf,
    /// Filter profile keeping all routable ways (e.g. `all.brf`).
    pub filter_profile_path: PathBuf,
    /// Optional report profile for relation conflict detection (e.g. `trekking.brf`).
    pub report_profile_path: Option<PathBuf>,
    /// Optional soft-access check profile for relation conflict resolution (e.g. `softaccess.brf`).
    pub check_profile_path: Option<PathBuf>,
    /// Primary DEM directory containing `srtm_XX_YY.bef` or `.hgt` files.
    pub elevation_dir: Option<PathBuf>,
    /// Optional fallback DEM directory.
    pub elevation_fallback_dir: Option<PathBuf>,
    /// Output directory where 5°×5° `.rd5` segment files are written.
    pub output_dir: PathBuf,
    /// If false, cross-checks every encoded `MicroCache` by decoding it back.
    pub skip_encoding_check: bool,
}

/// Per-stage wall-clock timings (milliseconds) collected by [`build_segments`].
///
/// All values are measured with [`Instant`] within the current build and are intended for
/// telemetry and benchmark breakdowns. Zero denotes a stage that did not run or an empty build.
#[derive(Debug, Clone, Default)]
pub struct StageTimings {
    /// Loading `lookups.dat` and compiling the filter profile.
    pub profile_load_ms: f64,
    /// Pass 1 parallel PBF scan (ways and relations).
    pub pass1_pbf_ms: f64,
    /// Referenced-node sort/dedup, `NodeStore` allocation, and Pass 2 parallel PBF scan.
    pub pass2_pbf_ms: f64,
    /// Route relation merging and way-tag re-evaluation.
    pub relations_ms: f64,
    /// Tile assignment, border detection, DEM lookup, and position unification.
    pub indexing_dem_ms: f64,
    /// Way linking, MicroCache encoding, and `.rd5` container writing.
    pub linking_encode_ms: f64,
    /// Total wall-clock time for [`build_segments`] from entry to return.
    pub total_ms: f64,
}

/// Summary metrics returned by [`build_segments`].
#[derive(Debug, Clone, Default)]
pub struct BuildStats {
    pub nodes_parsed: u64,
    pub nodes_kept: u64,
    pub ways_parsed: u64,
    pub ways_kept: u64,
    pub relations_parsed: u64,
    pub restrictions_parsed: u64,
    pub segments_written: Vec<PathBuf>,
    /// Per-stage timing breakdown for this build.
    pub stage_timings: StageTimings,
}

#[inline]
fn set_bit(bits: &mut [u64], idx: u32) {
    bits[(idx / 64) as usize] |= 1u64 << (idx % 64);
}

#[inline]
fn get_bit(bits: &[u64], idx: u32) -> bool {
    (bits[(idx / 64) as usize] & (1u64 << (idx % 64))) != 0
}

/// Compact SoA node store indexed 1:1 by sorted, deduplicated OSM node IDs.
struct NodeStore {
    node_ids: Vec<i64>,
    lons: Vec<i32>,
    lats: Vec<i32>,
    elevs: Vec<i16>,
    present: Vec<u64>,
    node_descs: HashMap<u32, Arc<[u8]>, FastBuildHasher>,
    present_count: u64,
}

impl NodeStore {
    fn from_sorted_ids(node_ids: Vec<i64>) -> Result<Self> {
        if node_ids.len() >= u32::MAX as usize {
            return Err(MapCreatorError::InvalidData(
                "too many referenced nodes (>= u32::MAX)".into(),
            ));
        }
        let n = node_ids.len();
        Ok(Self {
            node_ids,
            lons: vec![0; n],
            lats: vec![0; n],
            elevs: vec![i16::MIN; n],
            present: vec![0u64; n.div_ceil(64)],
            node_descs: HashMap::with_hasher(FastBuildHasher),
            present_count: 0,
        })
    }

    #[inline]
    fn is_present(&self, idx: u32) -> bool {
        get_bit(&self.present, idx)
    }

    #[inline]
    fn index_of(&self, nid: i64) -> Option<u32> {
        self.node_ids.binary_search(&nid).ok().map(|i| i as u32)
    }

    #[inline]
    fn find_present(&self, nid: i64) -> Option<u32> {
        self.index_of(nid).filter(|&i| self.is_present(i))
    }

    #[inline]
    fn set_node(&mut self, idx: u32, ilon: i32, ilat: i32, description: Option<Arc<[u8]>>) {
        let was_present = self.is_present(idx);
        if !was_present {
            set_bit(&mut self.present, idx);
            self.present_count += 1;
        }
        self.lons[idx as usize] = ilon;
        self.lats[idx as usize] = ilat;
        match description {
            Some(desc) => {
                self.node_descs.insert(idx, desc);
            }
            None if was_present => {
                self.node_descs.remove(&idx);
            }
            None => {}
        }
    }
}

/// Compact CSR way descriptor referencing a slice in `WayStore::way_nodes`.
#[derive(Debug, Clone)]
struct RawWay {
    wid: i64,
    node_start: usize,
    node_len: u32,
    description: Arc<[u8]>,
    flags: u8,
}

#[inline]
fn compute_way_flags(
    way_ld: &[i32],
    bridge_idx: Option<usize>,
    tunnel_idx: Option<usize>,
) -> u8 {
    let mut flags = 0u8;
    if !bridge_idx.is_some_and(|i| way_ld[i] == 2) {
        flags |= NO_BRIDGE_BIT;
    }
    if !tunnel_idx.is_some_and(|i| way_ld[i] == 2) {
        flags |= NO_TUNNEL_BIT;
    }
    flags
}

struct WayStore {
    ways: Vec<RawWay>,
    way_nodes: Vec<i64>,
}

impl WayStore {
    fn new() -> Self {
        Self {
            ways: Vec::new(),
            way_nodes: Vec::new(),
        }
    }

    #[inline]
    fn nodes_of(&self, way: &RawWay) -> &[i64] {
        &self.way_nodes[way.node_start..way.node_start + way.node_len as usize]
    }
}

#[derive(Debug, Clone, Copy)]
struct RawRestriction {
    flags: u8,
    exceptions: i16,
    from_wid: i64,
    to_wid: i64,
    via_nid: i64,
    from_lon: i32,
    from_lat: i32,
    to_lon: i32,
    to_lat: i32,
}

impl RawRestriction {
    #[inline]
    fn from_value(
        restriction: &str,
        exceptions: i16,
        from_wid: i64,
        to_wid: i64,
        via_nid: i64,
    ) -> Self {
        let is_positive = restriction.starts_with("only_");
        let is_valid_kind =
            (is_positive || restriction.starts_with("no_")) && !restriction.contains("on_red");
        let mut flags = 0u8;
        if is_positive {
            flags |= RESTR_POSITIVE_BIT;
        }
        if is_valid_kind {
            flags |= RESTR_VALID_KIND_BIT;
        }
        Self {
            flags,
            exceptions,
            from_wid,
            to_wid,
            via_nid,
            from_lon: 0,
            from_lat: 0,
            to_lon: 0,
            to_lat: 0,
        }
    }

    #[inline]
    fn is_positive(&self) -> bool {
        (self.flags & RESTR_POSITIVE_BIT) != 0
    }

    #[inline]
    fn is_valid(&self) -> bool {
        self.from_lon != 0 && self.to_lon != 0 && (self.flags & RESTR_VALID_KIND_BIT) != 0
    }
}

/// Zero-copy application of BRouter's `OsmCutter.generatePseudoTags` for node tags.
#[inline]
fn populate_node_lookup_data(table: &LookupTable, tags: &[(&str, &str)], ld: &mut [i32]) {
    ld.fill(0);
    let mut has_concrete = false;
    let mut derived_concrete: Option<&str> = None;

    for &(k, v) in tags {
        if k == "access" && v == "unknown" {
            table.add_tag_to_data(k, "value_unknown", ld);
            continue;
        }
        if k == "concrete" {
            has_concrete = true;
        }
        if k == "surface"
            && let Some(rest) = v.strip_prefix("concrete:")
        {
            derived_concrete = Some(rest);
        }
        table.add_tag_to_data(k, v, ld);
    }
    if !has_concrete && let Some(c) = derived_concrete {
        table.add_tag_to_data("concrete", c, ld);
    }
}

/// Zero-copy application of `generatePseudoTags` + space-to-underscore normalization for way tags.
#[inline]
fn populate_way_lookup_data(
    table: &LookupTable,
    tags: &[(&str, &str)],
    ld: &mut [i32],
    norm_buf: &mut String,
) {
    ld.fill(0);
    let mut has_concrete = false;
    let mut derived_concrete: Option<&str> = None;

    for &(k, v) in tags {
        if k == "access" && v == "unknown" {
            table.add_tag_to_data(k, "value_unknown", ld);
            continue;
        }
        if k == "concrete" {
            has_concrete = true;
        }
        if k == "surface"
            && let Some(rest) = v.strip_prefix("concrete:")
        {
            derived_concrete = Some(rest);
        }
        add_way_tag_normalized(table, k, v, ld, norm_buf);
    }
    if !has_concrete && let Some(c) = derived_concrete {
        add_way_tag_normalized(table, "concrete", c, ld, norm_buf);
    }
}

#[inline]
fn add_way_tag_normalized(
    table: &LookupTable,
    k: &str,
    v: &str,
    ld: &mut [i32],
    norm_buf: &mut String,
) {
    if v.as_bytes().contains(&b' ') {
        norm_buf.clear();
        norm_buf.reserve(v.len());
        for ch in v.chars() {
            norm_buf.push(if ch == ' ' { '_' } else { ch });
        }
        table.add_tag_to_data(k, norm_buf, ld);
    } else {
        table.add_tag_to_data(k, v, ld);
    }
}

#[inline]
fn except_bit(tag: &str, bitpos: u8, s: &str) -> i16 {
    if s.split(';').map(str::trim).any(|part| part == tag) {
        1i16 << bitpos
    } else {
        0
    }
}

/// Pass-1 collector: ingests ways and relations, filters routable ways, builds compact
/// way store, inverted relation index (`way_id -> Vec<(name_idx, val)>`), and turn restrictions.
struct Pass1Collector {
    lookups: Arc<LookupMetadata>,
    way_eval: WayEvaluator,
    way_ld: Vec<i32>,
    way_unifier: ByteArrayUnifier,
    norm_buf: String,
    tagname_buf: String,
    cycle_highway_tag: Option<(usize, i32)>,
    bridge_idx: Option<usize>,
    tunnel_idx: Option<usize>,

    way_store: WayStore,
    /// Inverted route relation index: `way_id -> Vec<(lookup_name_idx, val_idx)>`.
    way_route_tags: HashMap<i64, Vec<(usize, i32)>, FastBuildHasher>,
    /// Inverted extra relation tags (e.g. `cycle_highway=yes`): `way_id -> Vec<(lookup_name_idx, val_idx)>`.
    way_extra_tags: HashMap<i64, Vec<(usize, i32)>, FastBuildHasher>,
    restrictions: Vec<RawRestriction>,

    ways_parsed: u64,
    relations_parsed: u64,
}

impl Pass1Collector {
    fn new(lookups: Arc<LookupMetadata>, filter_profile: Arc<CompiledProfile>) -> Self {
        let way_ld = lookups.way.new_lookup_data();
        let cycle_highway_tag = lookups.way.name_idx("cycle_highway").and_then(|name_idx| {
            lookups
                .way
                .value_idx(name_idx, "yes")
                .filter(|&val_idx| val_idx > 1)
                .map(|val_idx| (name_idx, val_idx as i32))
        });
        let bridge_idx = lookups.way.name_idx("bridge");
        let tunnel_idx = lookups.way.name_idx("tunnel");
        Self {
            lookups,
            way_eval: WayEvaluator::new(filter_profile),
            way_ld,
            way_unifier: ByteArrayUnifier::new(),
            norm_buf: String::with_capacity(64),
            tagname_buf: String::with_capacity(64),
            cycle_highway_tag,
            bridge_idx,
            tunnel_idx,
            way_store: WayStore::new(),
            way_route_tags: HashMap::with_hasher(FastBuildHasher),
            way_extra_tags: HashMap::with_hasher(FastBuildHasher),
            restrictions: Vec::new(),
            ways_parsed: 0,
            relations_parsed: 0,
        }
    }
}

impl PbfPass1Visitor for Pass1Collector {
    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(&str, &str)]) -> Result<()> {
        self.ways_parsed += 1;
        if tags.is_empty() || node_ids.len() < 2 {
            return Ok(());
        }

        populate_way_lookup_data(
            &self.lookups.way,
            tags,
            &mut self.way_ld,
            &mut self.norm_buf,
        );

        let Some(encoded) = self.lookups.way.encode(&self.way_ld) else {
            return Ok(());
        };
        let desc = self.way_unifier.unify(&encoded);

        // Filter way according to filter profile (e.g. all.brf) using single evaluate + inverse_builtins
        let fwd = self.way_eval.evaluate(false, &desc);
        let rev = self.way_eval.inverse_builtins();
        if fwd.cost_factor >= 10_000.0 && rev.cost_factor >= 10_000.0 {
            return Ok(());
        }

        let flags = compute_way_flags(&self.way_ld, self.bridge_idx, self.tunnel_idx);
        let node_start = self.way_store.way_nodes.len();
        self.way_store.way_nodes.extend_from_slice(node_ids);
        self.way_store.ways.push(RawWay {
            wid: id,
            node_start,
            node_len: node_ids.len() as u32,
            description: desc,
            flags,
        });
        Ok(())
    }

    fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()> {
        self.relations_parsed += 1;

        let mut route: Option<&str> = None;
        let mut network = "";
        let mut state = "";
        let mut rel_type: Option<&str> = None;
        let mut except: Option<&str> = None;
        let mut cycle_highway = false;

        for &(k, v) in rel.tags {
            match k {
                "route" => route = Some(v),
                "network" => network = v,
                "state" => state = v,
                "type" => rel_type = Some(v),
                "except" => except = Some(v),
                "cycle_highway" if v == "yes" => cycle_highway = true,
                _ => {}
            }
        }

        // Route relation (OsmCutter.nextRelation + RelationMerger.init)
        if let Some(r) = route {
            let val = if state == "proposed" { 3 } else { 2 };
            self.tagname_buf.clear();
            self.tagname_buf.push_str("route_");
            self.tagname_buf.push_str(r);
            self.tagname_buf.push('_');
            self.tagname_buf.push_str(network);
            if let Some(name_idx) = self.lookups.way.name_idx(&self.tagname_buf) {
                let entry = (name_idx, val);
                for &wid in rel.way_ids {
                    let list = self.way_route_tags.entry(wid).or_default();
                    if !list.contains(&entry) {
                        list.push(entry);
                    }
                }
            }
            if val == 2
                && cycle_highway
                && let Some(entry) = self.cycle_highway_tag
            {
                for &wid in rel.way_ids {
                    let list = self.way_extra_tags.entry(wid).or_default();
                    if !list.contains(&entry) {
                        list.push(entry);
                    }
                }
            }
        }

        // Turn restriction relation (matching OsmParser.addRelation + OsmCutter.nextRestriction)
        if rel_type == Some("restriction") && !rel.via_nids.is_empty() {
            let mut exceptions = 0i16;
            if let Some(ex) = except {
                exceptions |= except_bit("bicycle", 0, ex);
                exceptions |= except_bit("motorcar", 1, ex);
                exceptions |= except_bit("agricultural", 2, ex);
                exceptions |= except_bit("forestry", 2, ex);
                exceptions |= except_bit("psv", 3, ex);
                exceptions |= except_bit("hgv", 4, ex);
            }

            let single_via =
                rel.via_nids.len() == 1 && rel.from_wids.len() == 1 && rel.to_wids.len() == 1;

            for &(k, v) in rel.tags {
                if k != "restriction" {
                    continue;
                }
                if single_via {
                    self.restrictions.push(RawRestriction::from_value(
                        v,
                        exceptions,
                        rel.from_wids[0],
                        rel.to_wids[0],
                        rel.via_nids[0],
                    ));
                } else {
                    // Multi-via or incomplete restriction: keep placeholder so via node is not collapsed
                    for &via_nid in rel.via_nids {
                        self.restrictions
                            .push(RawRestriction::from_value(v, exceptions, 0, 0, via_nid));
                    }
                }
            }
        }

        Ok(())
    }
}

/// Pass-2 collector: loads ONLY nodes in sorted `NodeStore::node_ids` using a monotonic cursor
/// (with exponential galloping for large gaps and binary search fallback for unsorted PBFs).
struct Pass2Collector<'a> {
    lookups: &'a LookupMetadata,
    node_ld: Vec<i32>,
    node_unifier: ByteArrayUnifier,
    nodes: NodeStore,
    cursor: usize,
    prev_id: Option<i64>,
    pending_idx: Option<u32>,
    nodes_parsed: u64,
}

impl<'a> Pass2Collector<'a> {
    fn new(lookups: &'a LookupMetadata, nodes: NodeStore) -> Self {
        Self {
            lookups,
            node_ld: lookups.node.new_lookup_data(),
            node_unifier: ByteArrayUnifier::new(),
            nodes,
            cursor: 0,
            prev_id: None,
            pending_idx: None,
            nodes_parsed: 0,
        }
    }

    #[inline]
    fn locate_node(&mut self, id: i64) -> Option<u32> {
        let ids = &self.nodes.node_ids;
        let len = ids.len();
        if len == 0 {
            return None;
        }
        if self.prev_id.is_some_and(|p| id < p) {
            self.prev_id = Some(id);
            return match ids.binary_search(&id) {
                Ok(idx) => {
                    self.cursor = idx;
                    Some(idx as u32)
                }
                Err(insert_pos) => {
                    self.cursor = insert_pos;
                    None
                }
            };
        }
        self.prev_id = Some(id);
        let mut c = self.cursor;
        if c >= len {
            return None;
        }
        let cur_id = ids[c];
        if cur_id == id {
            return Some(c as u32);
        }
        if cur_id > id {
            return None;
        }
        c += 1;
        if c < len && ids[c] >= id {
            self.cursor = c;
            return (ids[c] == id).then_some(c as u32);
        }
        let mut step = 2usize;
        let mut lo = c;
        while lo + step < len && ids[lo + step] < id {
            lo += step;
            step = step.saturating_mul(2);
        }
        let hi = (lo + step + 1).min(len);
        match ids[lo..hi].binary_search(&id) {
            Ok(rel) => {
                let idx = lo + rel;
                self.cursor = idx;
                Some(idx as u32)
            }
            Err(rel) => {
                self.cursor = lo + rel;
                None
            }
        }
    }
}

impl PbfPass2Visitor for Pass2Collector<'_> {
    #[inline]
    fn want_node(&mut self, id: i64) -> bool {
        let found = self.locate_node(id);
        self.pending_idx = found;
        found.is_some()
    }

    #[inline]
    fn on_skipped_node(&mut self) {
        self.nodes_parsed += 1;
    }

    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()> {
        self.nodes_parsed += 1;
        let idx = self
            .pending_idx
            .take()
            .filter(|&i| self.nodes.node_ids[i as usize] == id)
            .or_else(|| self.locate_node(id));
        let Some(idx) = idx else {
            return Ok(());
        };
        // Ignore out-of-range coordinates (matching OsmCutter.getTileIndex)
        if coord.ilon < 0
            || coord.ilon >= 360_000_000
            || coord.ilat < 0
            || coord.ilat >= 180_000_000
        {
            return Ok(());
        }

        let description = if tags.is_empty() {
            None
        } else {
            populate_node_lookup_data(&self.lookups.node, tags, &mut self.node_ld);
            self.lookups
                .node
                .encode(&self.node_ld)
                .map(|b| self.node_unifier.unify(&b))
        };

        self.nodes.set_node(idx, coord.ilon, coord.ilat, description);
        Ok(())
    }
}

/// Unique position table per 5°×5° tile matching `PosUnifier.findUniquePos`,
/// backed by a single pre-sized `FastBuildHasher` set instead of 2,500 SipHash sets.
struct PositionUnifier {
    seen: HashSet<u64, FastBuildHasher>,
}

impl PositionUnifier {
    fn with_capacity(cap: usize) -> Self {
        Self {
            seen: HashSet::with_capacity_and_hasher(cap, FastBuildHasher),
        }
    }

    #[inline]
    fn check_add(&mut self, ilon: i32, ilat: i32) -> bool {
        let id = RawCoord::new(ilon, ilat).pack_id();
        self.seen.insert(id)
    }

    fn unify(&mut self, ilon: &mut i32, ilat: &mut i32) {
        if self.check_add(*ilon, *ilat) {
            return;
        }
        let londelta = if *ilon % 1_000_000 < 500_000 { 1 } else { -1 };
        let latdelta = if *ilat % 1_000_000 < 500_000 { 1 } else { -1 };
        for latsteps in 0..100 {
            for lonsteps in 0..=latsteps {
                let lon = *ilon + lonsteps * londelta;
                let lat = *ilat + latsteps * latdelta;
                if self.check_add(lon, lat) {
                    *ilon = lon;
                    *ilat = lat;
                    return;
                }
            }
        }
        warn!(
            ilon = *ilon,
            ilat = *ilat,
            "PositionUnifier saturated after 100 steps; node position not disambiguated"
        );
    }
}

/// Per-worker DEM lookup cache backed by a shared byte-budgeted LRU `ElevationProvider`.
/// Eliminates mutex contention by caching the active SRTM and HGT rasters locally while
/// decoding missing rasters concurrently outside the lock.
struct WorkerElevationLookup<'a> {
    shared: &'a Mutex<ElevationProvider>,
    primary_dir: Option<PathBuf>,
    fallback_dir: Option<PathBuf>,
    has_dirs: bool,
    read_buf: Vec<u8>,
    local_srtm: Option<(RasterKey, Option<Arc<ElevationRaster>>)>,
    local_hgt: Option<(RasterKey, Option<Arc<ElevationRaster>>)>,
}

impl<'a> WorkerElevationLookup<'a> {
    fn new(shared: &'a Mutex<ElevationProvider>) -> Self {
        let (primary_dir, fallback_dir, has_dirs) = {
            let guard = shared.lock().unwrap();
            let (p, f) = guard.dirs();
            (p.map(PathBuf::from), f.map(PathBuf::from), guard.has_dirs())
        };
        Self {
            shared,
            primary_dir,
            fallback_dir,
            has_dirs,
            read_buf: Vec::new(),
            local_srtm: None,
            local_hgt: None,
        }
    }

    fn resolve_key(&mut self, key: RasterKey) -> Option<Arc<ElevationRaster>> {
        let cached = {
            let mut guard = self.shared.lock().unwrap();
            guard.get_cached(key)
        };
        if let Some(hit) = cached {
            return hit;
        }
        // Decode outside the mutex so parallel tiles decompress/decode DEM rasters concurrently
        let loaded = ElevationProvider::load_key_with_buf(
            self.primary_dir.as_deref(),
            self.fallback_dir.as_deref(),
            key,
            &mut self.read_buf,
        )
        .map(Arc::new);
        {
            let mut guard = self.shared.lock().unwrap();
            // Another worker may have filled the same slot during our read.
            if let Some(hit) = guard.get_cached(key) {
                return hit;
            }
            guard.insert_cached(key, loaded.clone());
        }
        loaded
    }

    #[inline]
    fn get_elevation(&mut self, ilon: i32, ilat: i32) -> (i16, u8) {
        if !self.has_dirs {
            return (i16::MIN, 3);
        }
        let (sx, sy) = ElevationProvider::srtm_tile_indices(ilon, ilat);
        let srtm_key = RasterKey::Srtm(sx, sy);

        if let Some((k, ref r_opt)) = self.local_srtm
            && k == srtm_key
        {
            if let Some(r) = r_opt {
                return (
                    r.get_elevation(ilon, ilat),
                    ElevationProvider::elevation_type_for(srtm_key, r),
                );
            }
        } else {
            let r_opt = self.resolve_key(srtm_key);
            self.local_srtm = Some((srtm_key, r_opt.clone()));
            if let Some(r) = r_opt {
                return (
                    r.get_elevation(ilon, ilat),
                    ElevationProvider::elevation_type_for(srtm_key, &r),
                );
            }
        }

        let (lat_deg, lon_deg) = ElevationProvider::hgt_tile_indices(ilon, ilat);
        let hgt_key = RasterKey::Hgt(lat_deg, lon_deg);
        if let Some((k, ref r_opt)) = self.local_hgt
            && k == hgt_key
        {
            if let Some(r) = r_opt {
                return (
                    r.get_elevation(ilon, ilat),
                    ElevationProvider::elevation_type_for(hgt_key, r),
                );
            }
        } else {
            let r_opt = self.resolve_key(hgt_key);
            self.local_hgt = Some((hgt_key, r_opt.clone()));
            if let Some(r) = r_opt {
                return (
                    r.get_elevation(ilon, ilat),
                    ElevationProvider::elevation_type_for(hgt_key, &r),
                );
            }
        }

        (i16::MIN, 3)
    }
}

/// Compact arena node used during `WayLinker` phase (mirroring `OsmNodeP` / `OsmNodePT`).
/// Adjacency lives in CSR arrays (`adj_offsets` / `adj_edges`), while rare node descriptions
/// and turn restrictions live in sparse side tables guarded by `HAS_DESC_BIT` / `HAS_RESTRICTIONS_BIT`.
#[derive(Clone, Copy)]
struct LinkerNode {
    ilon: i32,
    ilat: i32,
    selev: i16,
    bits: u8,
}

impl LinkerNode {
    #[inline]
    fn get_selev(&self) -> i16 {
        if (self.bits & NO_BRIDGE_BIT) == 0 || (self.bits & NO_TUNNEL_BIT) == 0 {
            i16::MIN
        } else {
            self.selev
        }
    }

    #[inline]
    fn inc_way_count(&mut self) {
        if (self.bits & ANY_WAY_BIT) != 0 {
            self.bits |= MULTI_WAY_BIT;
        }
        self.bits |= ANY_WAY_BIT;
    }

    #[inline]
    fn is_transfer_node(&self, degree: usize) -> bool {
        (self.bits & (HAS_DESC_BIT | HAS_RESTRICTIONS_BIT | BORDER_BIT | MULTI_WAY_BIT)) == 0
            && degree == 2
    }

    #[inline]
    fn id64(&self) -> u64 {
        RawCoord::new(self.ilon, self.ilat).pack_id()
    }
}

#[derive(Clone, Copy)]
struct LinkerEdge {
    source: u32,
    target: u32,
    way_idx: u32,
}

impl LinkerEdge {
    #[inline]
    fn other(&self, from: u32) -> u32 {
        if self.source == from {
            self.target
        } else {
            self.source
        }
    }

    #[inline]
    fn is_reverse(&self, from: u32) -> bool {
        self.source != from
    }
}

#[inline]
fn adj_slice<'a>(adj_offsets: &[u32], adj_edges: &'a [u32], node_idx: u32) -> &'a [u32] {
    let i = node_idx as usize;
    &adj_edges[adj_offsets[i] as usize..adj_offsets[i + 1] as usize]
}

#[inline]
fn node_degree(adj_offsets: &[u32], node_idx: u32) -> usize {
    let i = node_idx as usize;
    (adj_offsets[i + 1] - adj_offsets[i]) as usize
}

/// Reusable scratch buffers hoisted across all micro-caches and nodes within a 5°×5° segment.
struct WriteNodeScratch {
    sorted: Vec<(u32, u32)>,
    node_buf: ByteWriter,
    internal_reverse: Vec<(u32, u32)>,
    chain: Vec<u32>,
    dp_pts: Vec<DpPoint>,
    dp_stack: Vec<(usize, usize)>,
}

impl WriteNodeScratch {
    fn new() -> Self {
        Self {
            sorted: Vec::with_capacity(128),
            node_buf: ByteWriter::with_capacity(256),
            internal_reverse: Vec::with_capacity(8),
            chain: Vec::with_capacity(32),
            dp_pts: Vec::with_capacity(32),
            dp_stack: Vec::with_capacity(32),
        }
    }
}

#[inline]
fn tile_key_5x5(ilon: i32, ilat: i32) -> (i32, i32) {
    (
        (ilon / 5_000_000) * 5_000_000,
        (ilat / 5_000_000) * 5_000_000,
    )
}

/// Compiles an OSM `.pbf` file (plus optional DEM `.bef`/`.hgt` directory) into 5°×5° `.rd5` segments.
pub fn build_segments(config: &MapCreatorConfig) -> Result<BuildStats> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    build_segments_with_threads(config, threads)
}

pub(crate) fn build_segments_with_threads(
    config: &MapCreatorConfig,
    threads: usize,
) -> Result<BuildStats> {
    let total_start = Instant::now();
    fs::create_dir_all(&config.output_dir)?;

    let workers = threads.max(1);
    let profile_start = Instant::now();
    let lookups = Arc::new(LookupMetadata::from_file(&config.lookups_path)?);
    let empty_params = HashMap::new();
    let filter_profile = Arc::new(CompiledProfile::from_file(
        &config.filter_profile_path,
        Arc::clone(&lookups),
        &empty_params,
    )?);
    let profile_load_ms = profile_start.elapsed().as_secs_f64() * 1000.0;

    // 1. Two-pass parallel PBF ingest:
    //    Pass 1 parses ways + relations and records referenced way nodes.
    //    Pass 2 loads ONLY nodes referenced by kept ways (skipping ~90-95% of PBF nodes).
    let pass1_start = Instant::now();
    let mut pass1 = Pass1Collector::new(Arc::clone(&lookups), Arc::clone(&filter_profile));
    let node_blob_index = parse_pbf_file_pass1(&config.pbf_path, workers, &mut pass1)?;
    let pass1_pbf_ms = pass1_start.elapsed().as_secs_f64() * 1000.0;

    // Destructure & drop Pass-1 scratch before Pass 2 to minimize peak RAM
    let ways_parsed = pass1.ways_parsed;
    let relations_parsed = pass1.relations_parsed;
    let bridge_idx = pass1.bridge_idx;
    let tunnel_idx = pass1.tunnel_idx;
    let mut way_store = pass1.way_store;
    let mut way_unifier = pass1.way_unifier;
    let way_route_tags = pass1.way_route_tags;
    let way_extra_tags = pass1.way_extra_tags;
    let restrictions = pass1.restrictions;
    drop(pass1.way_eval);
    drop(pass1.way_ld);
    drop(pass1.norm_buf);
    drop(pass1.tagname_buf);

    if way_store.ways.len() >= u32::MAX as usize {
        return Err(MapCreatorError::InvalidData(
            "too many kept ways (>= u32::MAX)".into(),
        ));
    }

    let pass2_start = Instant::now();
    let mut node_ids = way_store.way_nodes.clone();
    node_ids.sort_unstable();
    node_ids.dedup();
    node_ids.shrink_to_fit();
    let node_store = NodeStore::from_sorted_ids(node_ids)?;

    let mut pass2 = Pass2Collector::new(&lookups, node_store);
    parse_pbf_file_pass2(&config.pbf_path, node_blob_index, workers, &mut pass2)?;
    let pass2_pbf_ms = pass2_start.elapsed().as_secs_f64() * 1000.0;

    let nodes_parsed = pass2.nodes_parsed;
    let mut nodes = pass2.nodes;
    let nodes_kept = nodes.present_count;
    drop(pass2.node_unifier);
    drop(pass2.node_ld);

    info!(
        nodes = nodes_parsed,
        kept_nodes = nodes_kept,
        ways = ways_parsed,
        kept_ways = way_store.ways.len(),
        relations = relations_parsed,
        restrictions = restrictions.len(),
        "parsed PBF (two-pass)"
    );

    // 2. Merge route relations into way tag vectors (RelationMerger) in O(memberships)
    let relations_start = Instant::now();
    if !way_route_tags.is_empty() {
        let mut report_eval = match &config.report_profile_path {
            Some(p) => Some(WayEvaluator::new(Arc::new(CompiledProfile::from_file(
                p,
                Arc::clone(&lookups),
                &empty_params,
            )?))),
            None => None,
        };
        let mut check_eval = match &config.check_profile_path {
            Some(p) => Some(WayEvaluator::new(Arc::new(CompiledProfile::from_file(
                p,
                Arc::clone(&lookups),
                &empty_params,
            )?))),
            None => None,
        };

        let mut ld = lookups.way.new_lookup_data();
        for way in &mut way_store.ways {
            let Some(route_entries) = way_route_tags.get(&way.wid) else {
                continue;
            };
            let mut ok = true;
            if let Some(re) = report_eval.as_mut() {
                let r_fwd = re.evaluate(false, &way.description);
                let r_rev = re.inverse_builtins();
                if r_fwd.cost_factor >= 10_000.0 && r_rev.cost_factor >= 10_000.0 {
                    ok = if let Some(ce) = check_eval.as_mut() {
                        let c_fwd = ce.evaluate(false, &way.description);
                        let c_rev = ce.inverse_builtins();
                        c_fwd.cost_factor < 10_000.0 || c_rev.cost_factor < 10_000.0
                    } else {
                        false
                    };
                }
            }
            if !ok {
                continue;
            }
            lookups.way.decode(&mut ld, false, &way.description);
            for &(name_idx, val) in route_entries {
                lookups
                    .way
                    .add_smallest_value_index_by_idx(name_idx, val, &mut ld);
            }
            if let Some(extra_entries) = way_extra_tags.get(&way.wid) {
                for &(name_idx, val) in extra_entries {
                    lookups.way.set_value_index_by_idx(name_idx, val, &mut ld);
                }
            }
            if let Some(enc) = lookups.way.encode(&ld) {
                let new_desc = way_unifier.unify(&enc);
                if !Arc::ptr_eq(&new_desc, &way.description) {
                    way.description = new_desc;
                    way.flags = WAY_RELATION_MODIFIED_BIT
                        | compute_way_flags(&ld, bridge_idx, tunnel_idx);
                }
            }
        }
        drop(report_eval);
        drop(check_eval);
    }
    // Free relation indices and way unifier immediately after RelationMerger
    drop(way_route_tags);
    drop(way_extra_tags);
    drop(way_unifier);
    let relations_ms = relations_start.elapsed().as_secs_f64() * 1000.0;

    // 3. Assign nodes to 5°×5° tiles, detect border nodes, add DEM elevation & unify positions (WayCutter5 + PosUnifier)
    let indexing_start = Instant::now();
    // Dense u32 indices are pushed in ascending order, so each tile's list is already sorted by nid.
    let mut tile_nodes: BTreeMap<(i32, i32), Vec<u32>> = BTreeMap::new();
    for idx in 0..nodes.node_ids.len() {
        let idx_u32 = idx as u32;
        if !nodes.is_present(idx_u32) {
            continue;
        }
        let tk = tile_key_5x5(nodes.lons[idx], nodes.lats[idx]);
        tile_nodes.entry(tk).or_default().push(idx_u32);
    }

    let mut tile_ways: BTreeMap<(i32, i32), Vec<u32>> = BTreeMap::new();
    let mut border_bits: Vec<u64> = vec![0u64; nodes.node_ids.len().div_ceil(64)];
    let mut hit_tiles: Vec<(i32, i32)> = Vec::with_capacity(4);

    for (w_idx, way) in way_store.ways.iter().enumerate() {
        hit_tiles.clear();
        let mut prev_tk: Option<(i32, i32)> = None;
        let mut prev_idx: Option<u32> = None;

        for &nid in way_store.nodes_of(way) {
            let n_idx = nodes.index_of(nid);
            let tk = n_idx
                .filter(|&i| nodes.is_present(i))
                .map(|i| tile_key_5x5(nodes.lons[i as usize], nodes.lats[i as usize]));
            if let Some(t) = tk
                && !hit_tiles.contains(&t)
            {
                hit_tiles.push(t);
            }
            if let (Some(pt), Some(pn)) = (prev_tk, prev_idx)
                && tk != Some(pt)
            {
                set_bit(&mut border_bits, pn);
            }
            if let Some(t) = tk
                && let Some(cur) = n_idx
                && prev_idx.is_some()
                && prev_tk != Some(t)
            {
                set_bit(&mut border_bits, cur);
            }
            prev_tk = tk;
            prev_idx = n_idx;
        }

        for &t in &hit_tiles {
            tile_ways.entry(t).or_default().push(w_idx as u32);
        }
    }
    drop(hit_tiles);

    // PosUnifier pass: DEM elevation + unique positions per 5°×5° tile
    let mut tile_elev_type: HashMap<(i32, i32), u8, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(tile_nodes.len(), FastBuildHasher);

    if tile_nodes.len() <= 1 || workers <= 1 {
        let mut elev_provider = ElevationProvider::new(
            config.elevation_dir.clone(),
            config.elevation_fallback_dir.clone(),
        );
        for (&tk, idxs) in &tile_nodes {
            let mut unifier = PositionUnifier::with_capacity(idxs.len());
            let mut elev_type = 3u8;
            for &idx in idxs {
                let i = idx as usize;
                let selev = elev_provider.get_elevation(nodes.lons[i], nodes.lats[i]);
                nodes.elevs[i] = selev;
                if selev != i16::MIN {
                    elev_type = elev_provider.last_elevation_type;
                }
                unifier.unify(&mut nodes.lons[i], &mut nodes.lats[i]);
            }
            tile_elev_type.insert(tk, elev_type);
        }
        drop(elev_provider);
    } else {
        // Parallel PosUnifier across independent 5°×5° tiles
        let shared_elev = Mutex::new(ElevationProvider::new(
            config.elevation_dir.clone(),
            config.elevation_fallback_dir.clone(),
        ));
        let tile_slices: Vec<((i32, i32), &[u32])> = tile_nodes
            .iter()
            .map(|(&tk, idxs)| (tk, idxs.as_slice()))
            .collect();

        let next_idx = AtomicUsize::new(0);
        type TilePosResult = (u8, Vec<(i32, i32, i16)>);
        let tile_results: Vec<Mutex<Option<TilePosResult>>> =
            (0..tile_slices.len()).map(|_| Mutex::new(None)).collect();
        // Each DEM worker can pin an evicted 5° raster and its input buffer.
        // Keep at most two such working sets, independent of host CPU count.
        // PBF decoding and segment encoding still use the full worker pool.
        let pos_workers = if shared_elev.lock().unwrap().has_dirs() {
            workers.min(2)
        } else {
            workers
        }
        .min(tile_slices.len());

        std::thread::scope(|s| {
            let nodes_ref = &nodes;
            let slices_ref = &tile_slices;
            let next_ref = &next_idx;
            let results_ref = &tile_results;
            let shared_elev_ref = &shared_elev;

            for _ in 0..pos_workers {
                s.spawn(move || {
                    let mut elev = WorkerElevationLookup::new(shared_elev_ref);
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= slices_ref.len() {
                            break;
                        }
                        let (_, idxs) = slices_ref[idx];
                        let mut unifier = PositionUnifier::with_capacity(idxs.len());
                        let mut elev_type = 3u8;
                        let mut updates = Vec::with_capacity(idxs.len());
                        for &node_idx in idxs {
                            let i = node_idx as usize;
                            let mut ilon = nodes_ref.lons[i];
                            let mut ilat = nodes_ref.lats[i];
                            let (selev, et) = elev.get_elevation(ilon, ilat);
                            if selev != i16::MIN {
                                elev_type = et;
                            }
                            unifier.unify(&mut ilon, &mut ilat);
                            updates.push((ilon, ilat, selev));
                        }
                        *results_ref[idx].lock().unwrap() = Some((elev_type, updates));
                    }
                });
            }
        });
        drop(shared_elev);

        for (idx, (tk, idxs)) in tile_slices.into_iter().enumerate() {
            let (elev_type, updates) = tile_results[idx]
                .lock()
                .unwrap()
                .take()
                .expect("tile PosUnifier result missing");
            tile_elev_type.insert(tk, elev_type);
            for (&node_idx, (ilon, ilat, selev)) in idxs.iter().zip(updates) {
                let i = node_idx as usize;
                nodes.lons[i] = ilon;
                nodes.lats[i] = ilat;
                nodes.elevs[i] = selev;
            }
        }
    }

    // Group turn restrictions by dense via node index for fast attachment
    let restrictions_parsed = restrictions.len() as u64;
    let mut restrictions_by_via: HashMap<u32, Vec<RawRestriction>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher);
    for r in restrictions {
        if let Some(via_idx) = nodes.find_present(r.via_nid) {
            restrictions_by_via.entry(via_idx).or_default().push(r);
        }
    }

    let indexing_dem_ms = indexing_start.elapsed().as_secs_f64() * 1000.0;

    // 4. WayLinker pass: build 5°×5° .rd5 segment files (parallelized across independent segments)
    let linking_start = Instant::now();

    let creation_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);

    let jobs: Vec<((i32, i32), &[u32])> = tile_ways
        .iter()
        .map(|(&tk, way_indices)| (tk, way_indices.as_slice()))
        .collect();

    let mut segments_written = Vec::with_capacity(jobs.len());

    if jobs.len() <= 1 || workers <= 1 {
        let mut way_eval = WayEvaluator::new(Arc::clone(&filter_profile));
        let mut dup_targets: HashMap<u32, u32, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher);
        let mut write_scratch = WriteNodeScratch::new();

        for (tk, way_indices) in jobs {
            if let Some(out_path) = compile_segment(
                tk,
                way_indices,
                &tile_nodes,
                &nodes,
                &way_store,
                &border_bits,
                &restrictions_by_via,
                &tile_elev_type,
                lookups.lookup_version,
                lookups.lookup_minor_version,
                creation_ts,
                config,
                &mut way_eval,
                &mut dup_targets,
                &mut write_scratch,
            )? {
                segments_written.push(out_path);
            }
        }
    } else {
        let next_job = AtomicUsize::new(0);
        let job_results: Vec<Mutex<Option<Result<Option<PathBuf>>>>> =
            (0..jobs.len()).map(|_| Mutex::new(None)).collect();
        let seg_workers = workers.min(jobs.len());

        std::thread::scope(|s| {
            let jobs_ref = &jobs;
            let next_ref = &next_job;
            let results_ref = &job_results;
            let tile_nodes_ref = &tile_nodes;
            let nodes_ref = &nodes;
            let way_store_ref = &way_store;
            let border_bits_ref = &border_bits;
            let restrictions_ref = &restrictions_by_via;
            let tile_elev_ref = &tile_elev_type;
            let lookup_version = lookups.lookup_version;
            let lookup_minor_version = lookups.lookup_minor_version;
            let filter_profile_ref = &filter_profile;

            for _ in 0..seg_workers {
                s.spawn(move || {
                    let mut way_eval = WayEvaluator::new(Arc::clone(filter_profile_ref));
                    let mut dup_targets: HashMap<u32, u32, FastBuildHasher> =
                        HashMap::with_hasher(FastBuildHasher);
                    let mut write_scratch = WriteNodeScratch::new();

                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= jobs_ref.len() {
                            break;
                        }
                        let (tk, way_indices) = jobs_ref[idx];
                        let res = compile_segment(
                            tk,
                            way_indices,
                            tile_nodes_ref,
                            nodes_ref,
                            way_store_ref,
                            border_bits_ref,
                            restrictions_ref,
                            tile_elev_ref,
                            lookup_version,
                            lookup_minor_version,
                            creation_ts,
                            config,
                            &mut way_eval,
                            &mut dup_targets,
                            &mut write_scratch,
                        );
                        *results_ref[idx].lock().unwrap() = Some(res);
                    }
                });
            }
        });

        // Collect outputs in deterministic `tile_ways` (`BTreeMap`) order
        for slot in job_results {
            if let Some(res) = slot.lock().unwrap().take()
                && let Some(out_path) = res?
            {
                segments_written.push(out_path);
            }
        }
    }

    let linking_encode_ms = linking_start.elapsed().as_secs_f64() * 1000.0;
    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;

    Ok(BuildStats {
        nodes_parsed,
        nodes_kept,
        ways_parsed,
        ways_kept: way_store.ways.len() as u64,
        relations_parsed,
        restrictions_parsed,
        segments_written,
        stage_timings: StageTimings {
            profile_load_ms,
            pass1_pbf_ms,
            pass2_pbf_ms,
            relations_ms,
            indexing_dem_ms,
            linking_encode_ms,
            total_ms,
        },
    })
}

#[allow(clippy::too_many_arguments)]
fn compile_segment(
    (min_lon, min_lat): (i32, i32),
    way_indices: &[u32],
    tile_nodes: &BTreeMap<(i32, i32), Vec<u32>>,
    nodes: &NodeStore,
    way_store: &WayStore,
    border_bits: &[u64],
    restrictions_by_via: &HashMap<u32, Vec<RawRestriction>, FastBuildHasher>,
    tile_elev_type: &HashMap<(i32, i32), u8, FastBuildHasher>,
    lookup_version: i16,
    lookup_minor_version: i16,
    creation_ts: i64,
    config: &MapCreatorConfig,
    way_eval: &mut WayEvaluator,
    dup_targets: &mut HashMap<u32, u32, FastBuildHasher>,
    write_scratch: &mut WriteNodeScratch,
) -> Result<Option<PathBuf>> {
    let Some(tile_idxs) = tile_nodes.get(&(min_lon, min_lat)) else {
        return Ok(None);
    };

    // Preallocate for local tile nodes + modest border margin (not global border count)
    let mut arena_nodes: Vec<LinkerNode> = Vec::with_capacity(tile_idxs.len() + 256);
    let mut nid_to_idx: HashMap<i64, u32, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(tile_idxs.len() + 64, FastBuildHasher);
    let mut arena_node_descs: HashMap<u32, &[u8], FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher);
    let mut arena_restrictions: HashMap<u32, Vec<RawRestriction>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher);

    // Insert all nodes owned by this tile
    for &global_idx in tile_idxs {
        if arena_nodes.len() >= u32::MAX as usize {
            return Err(MapCreatorError::InvalidData(
                "too many segment arena nodes (>= u32::MAX)".into(),
            ));
        }
        let gi = global_idx as usize;
        let idx = arena_nodes.len() as u32;
        let mut bits = 0u8;
        if get_bit(border_bits, global_idx) {
            bits |= BORDER_BIT;
        }
        if let Some(desc) = nodes.node_descs.get(&global_idx) {
            bits |= HAS_DESC_BIT;
            arena_node_descs.insert(idx, desc.as_ref());
        }
        if let Some(rests) = restrictions_by_via.get(&global_idx)
            && !rests.is_empty()
        {
            bits |= HAS_RESTRICTIONS_BIT;
            arena_restrictions.insert(idx, rests.clone());
        }
        arena_nodes.push(LinkerNode {
            ilon: nodes.lons[gi],
            ilat: nodes.lats[gi],
            selev: nodes.elevs[gi],
            bits,
        });
        nid_to_idx.insert(nodes.node_ids[gi], idx);
    }

    // Insert external border nodes referenced by ways touching this tile
    for &w_idx in way_indices {
        for &nid in way_store.nodes_of(&way_store.ways[w_idx as usize]) {
            if nid_to_idx.contains_key(&nid) {
                continue;
            }
            if let Some(global_idx) = nodes.find_present(nid)
                && get_bit(border_bits, global_idx)
            {
                if arena_nodes.len() >= u32::MAX as usize {
                    return Err(MapCreatorError::InvalidData(
                        "too many segment arena nodes (>= u32::MAX)".into(),
                    ));
                }
                let gi = global_idx as usize;
                let idx = arena_nodes.len() as u32;
                let mut bits = BORDER_BIT;
                if let Some(desc) = nodes.node_descs.get(&global_idx) {
                    bits |= HAS_DESC_BIT;
                    arena_node_descs.insert(idx, desc.as_ref());
                }
                arena_nodes.push(LinkerNode {
                    ilon: nodes.lons[gi],
                    ilat: nodes.lats[gi],
                    selev: nodes.elevs[gi],
                    bits,
                });
                nid_to_idx.insert(nid, idx);
            }
        }
    }

    let mut arena_edges: Vec<LinkerEdge> = Vec::with_capacity(way_indices.len() * 4);
    let mut degrees: Vec<u32> = vec![0u32; arena_nodes.len()];

    // Link ways (WayLinker.nextWay) — pass 1 collects edges and node degrees in exact order
    for &w_idx in way_indices {
        let way = &way_store.ways[w_idx as usize];
        // Ways already passed `filter_profile` in Pass 1; only re-evaluate if RelationMerger mutated tags
        if (way.flags & WAY_RELATION_MODIFIED_BIT) != 0 {
            let fwd = way_eval.evaluate(false, &way.description);
            let rev = way_eval.inverse_builtins();
            if fwd.cost_factor >= 10_000.0 && rev.cost_factor >= 10_000.0 {
                continue;
            }
        }

        let way_bits = way.flags & (NO_BRIDGE_BIT | NO_TUNNEL_BIT);

        let mut prev_idx: Option<u32> = None;
        for &nid in way_store.nodes_of(way) {
            let cur_idx = nid_to_idx.get(&nid).copied();
            if let (Some(n1), Some(n2)) = (prev_idx, cur_idx)
                && n1 != n2
            {
                // Resolve turn restrictions on both ends
                resolve_restriction(
                    &mut arena_nodes,
                    &mut arena_restrictions,
                    n1,
                    n2,
                    way.wid,
                    true,
                );
                resolve_restriction(
                    &mut arena_nodes,
                    &mut arena_restrictions,
                    n2,
                    n1,
                    way.wid,
                    false,
                );

                arena_edges.push(LinkerEdge {
                    source: n1,
                    target: n2,
                    way_idx: w_idx,
                });
                degrees[n1 as usize] += 1;
                degrees[n2 as usize] += 1;

                let n1u = n1 as usize;
                let n2u = n2 as usize;
                let c1_lon = arena_nodes[n1u].ilon / CELL_SIZE;
                let c1_lat = arena_nodes[n1u].ilat / CELL_SIZE;
                let c2_lon = arena_nodes[n2u].ilon / CELL_SIZE;
                let c2_lat = arena_nodes[n2u].ilat / CELL_SIZE;
                if c1_lon != c2_lon || c1_lat != c2_lat {
                    arena_nodes[n2u].inc_way_count();
                }
            }
            if let Some(n2) = cur_idx {
                let n2u = n2 as usize;
                arena_nodes[n2u].bits |= way_bits;
                arena_nodes[n2u].inc_way_count();
            }
            prev_idx = cur_idx;
        }
    }
    drop(nid_to_idx);

    if arena_edges.len() >= u32::MAX as usize {
        return Err(MapCreatorError::InvalidData(
            "too many segment edges (>= u32::MAX)".into(),
        ));
    }
    let total_adj = arena_edges
        .len()
        .checked_mul(2)
        .filter(|&n| n <= u32::MAX as usize)
        .ok_or_else(|| MapCreatorError::InvalidData("segment CSR adjacency overflow".into()))?;

    // Build two-pass CSR adjacency arrays preserving exact edge insertion order per node
    let mut adj_offsets: Vec<u32> = Vec::with_capacity(arena_nodes.len() + 1);
    adj_offsets.push(0);
    let mut acc = 0u32;
    for deg in &mut degrees {
        let d = *deg;
        *deg = acc;
        acc += d;
        adj_offsets.push(acc);
    }
    let mut adj_edges: Vec<u32> = vec![0u32; total_adj];
    for (e_idx, edge) in arena_edges.iter().enumerate() {
        let ei = e_idx as u32;
        let n1 = edge.source as usize;
        let n2 = edge.target as usize;
        adj_edges[degrees[n1] as usize] = ei;
        degrees[n1] += 1;
        adj_edges[degrees[n2] as usize] = ei;
        degrees[n2] += 1;
    }
    drop(degrees);

    // Cleanup duplicate targets (OsmNodeP.checkDuplicateTargets) using hoisted scratch buffers
    for n_idx in 0..arena_nodes.len() as u32 {
        let deg = node_degree(&adj_offsets, n_idx);
        if deg == 0 || arena_nodes[n_idx as usize].is_transfer_node(deg) {
            continue;
        }
        check_duplicate_targets(
            &mut arena_nodes,
            &arena_edges,
            &adj_offsets,
            &adj_edges,
            n_idx,
            dup_targets,
        );
    }

    // Bucket non-transfer nodes into 25 (1°×1°) tiles × 1024 (1/32°×1/32°) micro-caches
    let max_lon = min_lon + 5_000_000;
    let max_lat = min_lat + 5_000_000;
    let mut seg_lists: [Vec<u32>; 25] = std::array::from_fn(|_| Vec::new());

    for (n_idx, n) in arena_nodes.iter().enumerate() {
        let ni = n_idx as u32;
        let deg = node_degree(&adj_offsets, ni);
        if deg == 0 || n.is_transfer_node(deg) {
            continue;
        }
        if n.ilon < min_lon || n.ilon >= max_lon || n.ilat < min_lat || n.ilat >= max_lat {
            continue;
        }
        let lon_deg = ((n.ilon - min_lon) / 1_000_000) as usize;
        let lat_deg = ((n.ilat - min_lat) / 1_000_000) as usize;
        seg_lists[lon_deg * 5 + lat_deg].push(ni);
    }

    const NCACHES: usize = (DIVISOR * DIVISOR) as usize;
    let mut rd5_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let mut sub_counts = [0u32; NCACHES];
    let mut sub_offsets = [0u32; NCACHES + 1];
    let mut sub_cursors = [0u32; NCACHES];
    let mut sub_nodes_buf: Vec<u32> = Vec::new();

    for lon_deg in 0..5usize {
        for lat_deg in 0..5usize {
            let tile_idx = lon_deg * 5 + lat_deg;
            let seg_nodes = &seg_lists[tile_idx];
            if seg_nodes.is_empty() {
                continue;
            }

            sub_counts.fill(0);
            for &n_idx in seg_nodes {
                let n = &arena_nodes[n_idx as usize];
                let sub_lon = (n.ilon - min_lon) / CELL_SIZE - DIVISOR * (lon_deg as i32);
                let sub_lat = (n.ilat - min_lat) / CELL_SIZE - DIVISOR * (lat_deg as i32);
                let si = (sub_lat * DIVISOR + sub_lon) as usize;
                sub_counts[si] += 1;
            }

            let mut off = 0u32;
            sub_offsets[0] = 0;
            for si in 0..NCACHES {
                sub_cursors[si] = off;
                off += sub_counts[si];
                sub_offsets[si + 1] = off;
            }

            sub_nodes_buf.resize(seg_nodes.len(), 0);
            for &n_idx in seg_nodes {
                let n = &arena_nodes[n_idx as usize];
                let sub_lon = (n.ilon - min_lon) / CELL_SIZE - DIVISOR * (lon_deg as i32);
                let sub_lat = (n.ilat - min_lat) / CELL_SIZE - DIVISOR * (lat_deg as i32);
                let si = (sub_lat * DIVISOR + sub_lon) as usize;
                sub_nodes_buf[sub_cursors[si] as usize] = n_idx;
                sub_cursors[si] += 1;
            }

            let mut encoded_subs: Vec<Option<Vec<u8>>> = vec![None; NCACHES];
            for si in 0..NCACHES {
                let start = sub_offsets[si] as usize;
                let end = sub_offsets[si + 1] as usize;
                if start == end {
                    continue;
                }
                let sub_nodes = &sub_nodes_buf[start..end];
                let first = &arena_nodes[sub_nodes[0] as usize];
                let lon_idx_div = first.ilon / CELL_SIZE;
                let lat_idx_div = first.ilat / CELL_SIZE;
                let mut builder = MicroCacheBuilder::new(lon_idx_div, lat_idx_div, DIVISOR);
                let lon_base = lon_idx_div * CELL_SIZE;
                let lat_base = lat_idx_div * CELL_SIZE;

                // Sort nodes by 30-bit Morton shrink_id (preserving last-wins dedup on degenerate ties)
                write_scratch.sorted.clear();
                for &n_idx in sub_nodes {
                    let id64 = arena_nodes[n_idx as usize].id64();
                    let shrink = builder.shrink_id(id64);
                    write_scratch.sorted.push((shrink, n_idx));
                }
                write_scratch
                    .sorted
                    .sort_unstable_by_key(|&(shrink, idx)| (shrink, idx));

                let sorted_len = write_scratch.sorted.len();
                for pos in 0..sorted_len {
                    let (shrink_id, n_idx) = write_scratch.sorted[pos];
                    if pos + 1 < sorted_len && write_scratch.sorted[pos + 1].0 == shrink_id {
                        continue;
                    }
                    write_scratch.node_buf.clear();
                    if write_node_data2(
                        &arena_nodes,
                        &arena_node_descs,
                        &arena_restrictions,
                        &arena_edges,
                        &adj_offsets,
                        &adj_edges,
                        way_store,
                        n_idx,
                        lon_base,
                        lat_base,
                        &builder,
                        write_scratch,
                    ) {
                        builder.push_raw_node(shrink_id, write_scratch.node_buf.as_slice());
                    }
                }

                let mc = builder.finish();
                if !mc.is_empty() {
                    let encoded = mc.encode()?;
                    if !config.skip_encoding_check {
                        let decoded = MicroCache::decode(
                            &encoded,
                            lon_idx_div,
                            lat_idx_div,
                            DIVISOR,
                            None,
                            None,
                        )?;
                        if decoded.len() != mc.len() {
                            return Err(MapCreatorError::InvalidData(format!(
                                "MicroCache cross-check mismatch: expected {} nodes, got {}",
                                mc.len(),
                                decoded.len()
                            )));
                        }
                        for idx in 0..mc.len() {
                            if decoded.id_for_index(idx) != mc.id_for_index(idx)
                                || decoded.node_slice(idx) != mc.node_slice(idx)
                            {
                                return Err(MapCreatorError::InvalidData(format!(
                                    "MicroCache cross-check payload mismatch at node {idx}"
                                )));
                            }
                        }
                    }
                    encoded_subs[si] = Some(encoded);
                }
            }

            rd5_tiles[tile_idx] = Some(encoded_subs);
        }
    }

    let elev_type = tile_elev_type
        .get(&(min_lon, min_lat))
        .copied()
        .unwrap_or(3);
    let rd5_bytes = write_rd5_container_with_minor(
        lookup_version,
        lookup_minor_version,
        creation_ts,
        elev_type,
        &rd5_tiles,
    );

    let base_name = segment_base_name(min_lon / 1_000_000, min_lat / 1_000_000);
    let out_path = config.output_dir.join(format!("{base_name}.rd5"));
    fs::write(&out_path, &rd5_bytes)?;
    info!(file = %out_path.display(), bytes = rd5_bytes.len(), "wrote segment");
    Ok(Some(out_path))
}

#[inline]
fn resolve_restriction(
    nodes: &mut [LinkerNode],
    restrictions: &mut HashMap<u32, Vec<RawRestriction>, FastBuildHasher>,
    n1: u32,
    n2: u32,
    wid: i64,
    check_from: bool,
) {
    if (nodes[n2 as usize].bits & HAS_RESTRICTIONS_BIT) == 0 {
        return;
    }
    let Some(rests) = restrictions.get_mut(&n2) else {
        return;
    };
    let n1_lon = nodes[n1 as usize].ilon;
    let n1_lat = nodes[n1 as usize].ilat;
    let mut mark_n1_survivor = false;

    for r in rests {
        if r.from_wid == wid && (r.from_lon == 0 || check_from) {
            r.from_lon = n1_lon;
            r.from_lat = n1_lat;
            mark_n1_survivor = true;
        }
        if r.to_wid == wid && (r.to_lon == 0 || !check_from) {
            r.to_lon = n1_lon;
            r.to_lat = n1_lat;
            mark_n1_survivor = true;
        }
    }
    if mark_n1_survivor {
        nodes[n1 as usize].bits |= DP_SURVIVOR_BIT;
    }
}

fn walk_transfer_chain(
    nodes: &[LinkerNode],
    edges: &[LinkerEdge],
    adj_offsets: &[u32],
    adj_edges: &[u32],
    start_idx: u32,
    edge0: u32,
    mut chain: Option<&mut Vec<u32>>,
) -> Option<u32> {
    let mut cur_edge = Some(edge0);
    let mut origin = start_idx;
    let mut steps = 0usize;
    while let Some(ei) = cur_edge {
        steps += 1;
        if steps > 100_000 {
            return None;
        }
        let target = edges[ei as usize].other(origin);
        if let Some(c) = chain.as_deref_mut() {
            c.push(target);
        }
        let target_deg = node_degree(adj_offsets, target);
        if !nodes[target as usize].is_transfer_node(target_deg) {
            return Some(target);
        }
        cur_edge = adj_slice(adj_offsets, adj_edges, target)
            .iter()
            .copied()
            .find(|&next_e| edges[next_e as usize].other(target) != origin);
        origin = target;
    }
    None
}

fn check_duplicate_targets(
    nodes: &mut [LinkerNode],
    edges: &[LinkerEdge],
    adj_offsets: &[u32],
    adj_edges: &[u32],
    start_idx: u32,
    targets: &mut HashMap<u32, u32, FastBuildHasher>,
) {
    targets.clear();

    for &edge0 in adj_slice(adj_offsets, adj_edges, start_idx) {
        let Some(target) =
            walk_transfer_chain(nodes, edges, adj_offsets, adj_edges, start_idx, edge0, None)
        else {
            continue;
        };
        if let Some(old_edge) = targets.insert(target, edge0) {
            unify_duplicate_link(nodes, edges, adj_offsets, start_idx, old_edge);
            unify_duplicate_link(nodes, edges, adj_offsets, start_idx, edge0);
        }
    }
}

fn unify_duplicate_link(
    nodes: &mut [LinkerNode],
    edges: &[LinkerEdge],
    adj_offsets: &[u32],
    from: u32,
    edge_idx: u32,
) {
    if edges[edge_idx as usize].is_reverse(from) {
        return;
    }
    let t = edges[edge_idx as usize].other(from);
    if nodes[t as usize].is_transfer_node(node_degree(adj_offsets, t)) {
        nodes[t as usize].inc_way_count();
    }
}

/// Serializes one network node into MicroCache2's uncompressed node format
/// (exact port of `OsmNodeP.writeNodeData2`) using hoisted scratch buffers.
#[allow(clippy::too_many_arguments)]
fn write_node_data2(
    nodes: &[LinkerNode],
    node_descs: &HashMap<u32, &[u8], FastBuildHasher>,
    restrictions: &HashMap<u32, Vec<RawRestriction>, FastBuildHasher>,
    edges: &[LinkerEdge],
    adj_offsets: &[u32],
    adj_edges: &[u32],
    way_store: &WayStore,
    n_idx: u32,
    lon_base: i32,
    lat_base: i32,
    builder: &MicroCacheBuilder,
    scratch: &mut WriteNodeScratch,
) -> bool {
    let node = &nodes[n_idx as usize];
    let w = &mut scratch.node_buf;

    // 1. Turn restrictions
    if (node.bits & HAS_RESTRICTIONS_BIT) != 0
        && let Some(rests) = restrictions.get(&n_idx)
    {
        for r in rests {
            if r.is_valid() {
                w.write_bool(true);
                w.write_i16(r.exceptions);
                w.write_bool(r.is_positive());
                w.write_i32(r.from_lon);
                w.write_i32(r.from_lat);
                w.write_i32(r.to_lon);
                w.write_i32(r.to_lat);
            }
        }
    }
    w.write_bool(false);

    // 2. Elevation & node tags
    let desc = if (node.bits & HAS_DESC_BIT) != 0 {
        node_descs.get(&n_idx).copied()
    } else {
        None
    };
    w.write_i16(node.get_selev());
    w.write_var_bytes(desc);

    let mut has_links = false;
    scratch.internal_reverse.clear();

    for &edge0 in adj_slice(adj_offsets, adj_edges, n_idx) {
        scratch.chain.clear();
        scratch.chain.push(n_idx);
        let Some(target) = walk_transfer_chain(
            nodes,
            edges,
            adj_offsets,
            adj_edges,
            n_idx,
            edge0,
            Some(&mut scratch.chain),
        ) else {
            continue;
        };
        if target == n_idx {
            continue;
        }
        has_links = true;

        let is_reverse = edges[edge0 as usize].is_reverse(n_idx);
        let target_node = &nodes[target as usize];
        if is_reverse
            && target_node.ilon >= lon_base
            && target_node.ilon < lon_base + CELL_SIZE
            && target_node.ilat >= lat_base
            && target_node.ilat < lat_base + CELL_SIZE
        {
            scratch
                .internal_reverse
                .push((builder.shrink_id(target_node.id64()), target));
            continue;
        }

        let size_offset = w.write_size_placeholder();
        w.write_var_i32(target_node.ilon - node.ilon);
        w.write_var_i32(target_node.ilat - node.ilat);
        let edge_desc = &way_store.ways[edges[edge0 as usize].way_idx as usize].description;
        w.write_mode_and_desc(is_reverse, Some(edge_desc));

        // Write DP-filtered geometry for forward links with intermediate transfer nodes
        if !is_reverse && scratch.chain.len() > 2 {
            scratch.dp_pts.clear();
            for &idx in &scratch.chain {
                let n = &nodes[idx as usize];
                scratch.dp_pts.push(DpPoint {
                    ilon: n.ilon,
                    ilat: n.ilat,
                    survivor: (n.bits & DP_SURVIVOR_BIT) != 0,
                });
            }
            dp_filter_with_stack(&mut scratch.dp_pts, &mut scratch.dp_stack);

            let mut prev_lon = node.ilon;
            let mut prev_lat = node.ilat;
            let mut prev_selev = node.get_selev();
            for i in 1..(scratch.chain.len() - 1) {
                if scratch.dp_pts[i].survivor {
                    let tn = &nodes[scratch.chain[i] as usize];
                    let tn_selev = tn.get_selev();
                    w.write_var_i32(tn.ilon - prev_lon);
                    w.write_var_i32(tn.ilat - prev_lat);
                    w.write_var_i32(i32::from(tn_selev) - i32::from(prev_selev));
                    prev_lon = tn.ilon;
                    prev_lat = tn.ilat;
                    prev_selev = tn_selev;
                }
            }
        }
        w.inject_size(size_offset);
    }

    // Write internal reverse links in descending shrink_id order (matching OsmNodeP.writeNodeData2)
    scratch
        .internal_reverse
        .sort_by_key(|a| std::cmp::Reverse(a.0));
    for &(_, target) in &scratch.internal_reverse {
        let tn = &nodes[target as usize];
        let size_offset = w.write_size_placeholder();
        w.write_var_i32(tn.ilon - node.ilon);
        w.write_var_i32(tn.ilat - node.ilat);
        w.write_mode_and_desc(true, None);
        w.inject_size(size_offset);
    }

    has_links
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_core::{OutputFormat, RoutingEngine, RoutingRequest, WaypointInput};
    use brouter_mapaccess::{FileSegmentSource, PhysicalFile, SegmentSource};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn normalize_rd5(mut bytes: Vec<u8>) -> Vec<u8> {
        let len = bytes.len();
        if len >= 113 {
            bytes[len - 113..len - 105].fill(0);
        }
        bytes
    }

    #[test]
    fn dreieich_end_to_end_golden_parity() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let out_dir = std::env::temp_dir().join(format!("brouter_dreieich_test_{nonce}"));

        let cfg = MapCreatorConfig {
            pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
            lookups_path: PathBuf::from("../../fixtures/profiles2/lookups.dat"),
            filter_profile_path: PathBuf::from("../../fixtures/profiles2/all.brf"),
            report_profile_path: Some(PathBuf::from("../../fixtures/profiles2/trekking.brf")),
            check_profile_path: Some(PathBuf::from("../../fixtures/profiles2/softaccess.brf")),
            elevation_dir: Some(PathBuf::from("../../fixtures/map-creator")),
            elevation_fallback_dir: None,
            output_dir: out_dir.clone(),
            skip_encoding_check: false,
        };

        let stats = build_segments(&cfg).expect("build_segments should succeed");
        assert!(
            stats.nodes_parsed > 1000,
            "nodes_parsed={}",
            stats.nodes_parsed
        );
        assert!(stats.ways_kept > 100, "ways_kept={}", stats.ways_kept);
        // Dreieich spans lat 50.0 -> both E5_N45.rd5 and E5_N50.rd5 must be generated!
        assert!(
            out_dir.join("E5_N45.rd5").is_file() && out_dir.join("E5_N50.rd5").is_file(),
            "expected E5_N45.rd5 and E5_N50.rd5, got {:?}",
            stats.segments_written
        );

        // Verify integrity of generated .rd5 files
        let source = Arc::new(FileSegmentSource::new(&out_dir));
        for seg_name in ["E5_N45", "E5_N50"] {
            let reader = source.open_segment(seg_name).unwrap().unwrap();
            let pf = PhysicalFile::open(reader, None).unwrap();
            pf.check_integrity().expect("rd5 integrity check must pass");
        }

        // Golden route test matching upstream RoutingEngineTest.routeCrossingSegmentBorder!
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let profile = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap(),
        );
        let engine = RoutingEngine::new(source.clone(), profile);

        let mut req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
            WaypointInput::from_lon_lat("to", 8.723658, 49.997510),
        ]);
        req.format = OutputFormat::Gpx;
        let out = engine
            .route(&req)
            .expect("Dreieich border-crossing route must succeed");
        let track = out.track.expect("route must produce track");

        // Parse all 51 golden <trkpt lon="..." lat="..."> coordinates from fixtures/golden/testtrack0.gpx
        // and assert exact 51/51 microdegree coordinate parity across the E5_N50 -> E5_N45 border!
        let golden_gpx = fs::read_to_string("../../fixtures/golden/testtrack0.gpx")
            .expect("golden testtrack0.gpx must exist");
        let mut golden_coords = Vec::new();
        for line in golden_gpx.lines() {
            if let Some(lon_start) = line.find("lon=\"") {
                let rest = &line[lon_start + 5..];
                let lon_end = rest.find('"').unwrap();
                let lon: f64 = rest[..lon_end].parse().unwrap();
                let lat_start = rest.find("lat=\"").unwrap();
                let rest2 = &rest[lat_start + 5..];
                let lat_end = rest2.find('"').unwrap();
                let lat: f64 = rest2[..lat_end].parse().unwrap();
                golden_coords.push(RawCoord::from_lon_lat(lon, lat));
            }
        }
        assert_eq!(golden_coords.len(), 51, "golden fixture has 51 trackpoints");
        assert_eq!(
            track.nodes.len(),
            golden_coords.len(),
            "track point count must match golden testtrack0.gpx"
        );
        for (i, (actual, expected)) in track.nodes.iter().zip(&golden_coords).enumerate() {
            assert_eq!(
                actual.coord, *expected,
                "trackpoint {i} mismatch: actual={:?}, golden={:?}",
                actual.coord, expected
            );
            assert_ne!(
                actual.selev,
                i16::MIN,
                "trackpoint {i} should have DEM elevation"
            );
        }
        assert_eq!(track.distance, 710);
        assert_eq!(track.cost, 710);

        // Alternative route (alternativeidx=1) should also succeed
        let mut alt_req = req.clone();
        alt_req.alternative_idx = 1;
        let alt_out = engine
            .route(&alt_req)
            .expect("Dreieich alternative route must succeed");
        let alt_track = alt_out.track.unwrap();
        assert!(alt_track.distance >= track.distance);

        // Far-off destination test matching RoutingEngineTest.routeDestinationPointFarOff
        let far_req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
            WaypointInput::from_lon_lat("to", 16.723658, 49.997510),
        ]);
        assert!(
            engine.route(&far_req).is_err(),
            "far-off destination should fail"
        );

        // Parameter override test matching RoutingEngineTest.overrideParam
        let mut overrides = HashMap::new();
        overrides.insert("avoid_unsafe".to_owned(), "1.0".to_owned());
        let profile_override = Arc::new(
            CompiledProfile::from_file(
                "../../fixtures/profiles2/trekking.brf",
                Arc::clone(&lookups),
                &overrides,
            )
            .unwrap(),
        );
        let engine_ov = RoutingEngine::new(source.clone(), profile_override);
        let ov_req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.723037, 50.000491),
            WaypointInput::from_lon_lat("to", 8.712737, 50.002899),
        ]);
        let ov_out = engine_ov
            .route(&ov_req)
            .expect("overrideParam route must succeed");
        assert!(ov_out.track.unwrap().distance > 500);

        // High pass1coefficient profiles (e.g., gravel=4, vm-forum=2.5) must not overflow enqueue_limit
        for prof_name in ["gravel.brf", "vm-forum-liegerad-schnell.brf"] {
            let p = Arc::new(
                CompiledProfile::from_file(
                    format!("../../fixtures/profiles2/{prof_name}"),
                    Arc::clone(&lookups),
                    &HashMap::new(),
                )
                .unwrap(),
            );
            let eng = RoutingEngine::new(source.clone(), p);
            let out = eng
                .route(&req)
                .unwrap_or_else(|e| panic!("{prof_name} route must succeed: {e}"));
            assert!(
                out.track.unwrap().distance > 500,
                "{prof_name} track distance"
            );
        }

        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn parallel_and_single_threaded_produce_bit_identical_rd5() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let out_1 = std::env::temp_dir().join(format!("brouter_det_1_{nonce}"));
        let out_4 = std::env::temp_dir().join(format!("brouter_det_4_{nonce}"));

        let make_cfg = |out_dir: PathBuf| MapCreatorConfig {
            pbf_path: PathBuf::from("../../fixtures/map-creator/dreieich.pbf"),
            lookups_path: PathBuf::from("../../fixtures/profiles2/lookups.dat"),
            filter_profile_path: PathBuf::from("../../fixtures/profiles2/all.brf"),
            report_profile_path: Some(PathBuf::from("../../fixtures/profiles2/trekking.brf")),
            check_profile_path: Some(PathBuf::from("../../fixtures/profiles2/softaccess.brf")),
            elevation_dir: Some(PathBuf::from("../../fixtures/map-creator")),
            elevation_fallback_dir: None,
            output_dir: out_dir,
            skip_encoding_check: true,
        };

        let s1 = build_segments_with_threads(&make_cfg(out_1.clone()), 1).unwrap();
        let s4 = build_segments_with_threads(&make_cfg(out_4.clone()), 4).unwrap();

        assert_eq!(s1.nodes_parsed, s4.nodes_parsed);
        assert_eq!(s1.nodes_kept, s4.nodes_kept);
        assert_eq!(s1.ways_parsed, s4.ways_parsed);
        assert_eq!(s1.ways_kept, s4.ways_kept);
        assert_eq!(s1.relations_parsed, s4.relations_parsed);
        assert_eq!(s1.restrictions_parsed, s4.restrictions_parsed);
        assert_eq!(s1.segments_written.len(), s4.segments_written.len());

        for seg_name in ["E5_N45.rd5", "E5_N50.rd5"] {
            let b1 = normalize_rd5(fs::read(out_1.join(seg_name)).unwrap());
            let b4 = normalize_rd5(fs::read(out_4.join(seg_name)).unwrap());
            assert_eq!(b1, b4, "segment {seg_name} differs between 1 and 4 threads");
        }

        let _ = fs::remove_dir_all(&out_1);
        let _ = fs::remove_dir_all(&out_4);
    }

    #[test]
    fn pass2_collector_handles_unsorted_node_ids_identically() {
        let lookups = LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap();
        let ids = vec![10, 20, 50, 100, 1000, 1005, 50000];
        type TestNodeRecord<'a> = (i64, RawCoord, &'a [(&'a str, &'a str)]);
        let records: &[TestNodeRecord<'_>] = &[
            (5, RawCoord::new(100, 100), &[]),
            (10, RawCoord::new(1000, 2000), &[("highway", "traffic_signals")]),
            (20, RawCoord::new(1010, 2010), &[]),
            (35, RawCoord::new(1020, 2020), &[]),
            (100, RawCoord::new(1050, 2050), &[("barrier", "gate")]),
            (1000, RawCoord::new(1100, 2100), &[]),
            (50000, RawCoord::new(1200, 2200), &[]),
            (60000, RawCoord::new(1300, 2300), &[]),
        ];

        let run_order = |order: &[usize]| -> NodeStore {
            let store = NodeStore::from_sorted_ids(ids.clone()).unwrap();
            let mut collector = Pass2Collector::new(&lookups, store);
            for &i in order {
                let (id, coord, tags) = records[i];
                if collector.want_node(id) {
                    collector.on_node(id, coord, tags).unwrap();
                } else {
                    collector.on_skipped_node();
                }
            }
            assert_eq!(collector.nodes_parsed, order.len() as u64);
            collector.nodes
        };

        let sorted_order: Vec<usize> = (0..records.len()).collect();
        let unsorted_order = vec![7, 3, 5, 1, 6, 0, 4, 2];

        let s = run_order(&sorted_order);
        let u = run_order(&unsorted_order);

        assert_eq!(s.present_count, 5);
        assert_eq!(s.present_count, u.present_count);
        assert_eq!(s.present, u.present);
        assert_eq!(s.lons, u.lons);
        assert_eq!(s.lats, u.lats);
        assert_eq!(s.elevs, u.elevs);
        assert_eq!(s.node_descs.len(), u.node_descs.len());
        for (&idx, desc) in &s.node_descs {
            assert_eq!(u.node_descs.get(&idx).map(|d| d.as_ref()), Some(desc.as_ref()));
        }
        // Node 50 and 1005 were absent in input and must stay not-present
        assert!(!u.is_present(u.index_of(50).unwrap()));
        assert!(!u.is_present(u.index_of(1005).unwrap()));
        // Duplicate node: earlier tagged copy overwritten by later untagged copy clears description
        let idx10 = u.index_of(10).unwrap();
        assert!(u.node_descs.contains_key(&idx10));
        let mut dup = Pass2Collector::new(&lookups, u);
        assert!(dup.want_node(10));
        dup.on_node(10, RawCoord::new(1001, 2001), &[]).unwrap();
        assert_eq!(dup.nodes.present_count, 5);
        assert_eq!(dup.nodes.lons[idx10 as usize], 1001);
        assert_eq!(dup.nodes.lats[idx10 as usize], 2001);
        assert!(!dup.nodes.node_descs.contains_key(&idx10));
        // Struct sizes stay compact
        assert!(std::mem::size_of::<LinkerNode>() <= 16);
        assert_eq!(std::mem::size_of::<LinkerEdge>(), 12);
    }

    #[test]
    fn except_bit_matches_semicolon_delimited_tokens_only() {
        assert_eq!(except_bit("bicycle", 0, "no_bicycle"), 0);
        assert_eq!(except_bit("bicycle", 0, "motorbicycle"), 0);
        assert_eq!(except_bit("bicycle", 0, "motorcar; bicycle"), 1);
        assert_eq!(except_bit("motorcar", 1, "motorcar; bicycle"), 2);
    }
}

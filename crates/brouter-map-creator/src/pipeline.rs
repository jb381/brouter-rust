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

const NO_BRIDGE_BIT: u8 = 1;
const NO_TUNNEL_BIT: u8 = 2;
const BORDER_BIT: u8 = 4;
const ANY_WAY_BIT: u8 = 16;
const MULTI_WAY_BIT: u8 = 32;
const DP_SURVIVOR_BIT: u8 = 64;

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
    /// Pass 1 parallel PBF scan (ways, relations, used-node set).
    pub pass1_pbf_ms: f64,
    /// Pass 2 parallel PBF scan (referenced nodes only).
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

#[derive(Debug, Clone)]
struct RawNode {
    ilon: i32,
    ilat: i32,
    selev: i16,
    description: Option<Arc<[u8]>>,
}

/// Compact CSR way descriptor referencing a slice in `WayStore::way_nodes`.
#[derive(Debug, Clone)]
struct RawWay {
    wid: i64,
    node_start: usize,
    node_len: u32,
    description: Arc<[u8]>,
    relation_modified: bool,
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
    via_lon: i32,
    via_lat: i32,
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
            via_lon: 0,
            via_lat: 0,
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

/// Pass-1 collector: ingests ways and relations, filters routable ways, builds `used_nodes`,
/// inverted relation index (`way_id -> Vec<(name_idx, val)>`), and compact turn restrictions.
struct Pass1Collector {
    lookups: Arc<LookupMetadata>,
    way_eval: WayEvaluator,
    way_ld: Vec<i32>,
    way_unifier: ByteArrayUnifier,
    norm_buf: String,
    tagname_buf: String,
    cycle_highway_tag: Option<(usize, i32)>,

    way_store: WayStore,
    used_nodes: HashSet<i64, FastBuildHasher>,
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
        Self {
            lookups,
            way_eval: WayEvaluator::new(filter_profile),
            way_ld,
            way_unifier: ByteArrayUnifier::new(),
            norm_buf: String::with_capacity(64),
            tagname_buf: String::with_capacity(64),
            cycle_highway_tag,
            way_store: WayStore::new(),
            used_nodes: HashSet::with_hasher(FastBuildHasher),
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

        for &nid in node_ids {
            self.used_nodes.insert(nid);
        }
        let node_start = self.way_store.way_nodes.len();
        self.way_store.way_nodes.extend_from_slice(node_ids);
        self.way_store.ways.push(RawWay {
            wid: id,
            node_start,
            node_len: node_ids.len() as u32,
            description: desc,
            relation_modified: false,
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

/// Pass-2 collector: loads ONLY nodes referenced in `used_nodes`, skipping ~90-95% of PBF nodes.
struct Pass2Collector<'a> {
    lookups: &'a LookupMetadata,
    used_nodes: &'a HashSet<i64, FastBuildHasher>,
    node_ld: Vec<i32>,
    node_unifier: ByteArrayUnifier,
    nodes: HashMap<i64, RawNode, FastBuildHasher>,
    nodes_parsed: u64,
}

impl<'a> Pass2Collector<'a> {
    fn new(lookups: &'a LookupMetadata, used_nodes: &'a HashSet<i64, FastBuildHasher>) -> Self {
        Self {
            lookups,
            used_nodes,
            node_ld: lookups.node.new_lookup_data(),
            node_unifier: ByteArrayUnifier::new(),
            nodes: HashMap::with_capacity_and_hasher(used_nodes.len(), FastBuildHasher),
            nodes_parsed: 0,
        }
    }
}

impl PbfPass2Visitor for Pass2Collector<'_> {
    #[inline]
    fn want_node(&self, id: i64) -> bool {
        self.used_nodes.contains(&id)
    }

    #[inline]
    fn on_skipped_node(&mut self) {
        self.nodes_parsed += 1;
    }

    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()> {
        self.nodes_parsed += 1;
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

        self.nodes.insert(
            id,
            RawNode {
                ilon: coord.ilon,
                ilat: coord.ilat,
                selev: i16::MIN,
                description,
            },
        );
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

/// Arena node used during `WayLinker` phase (mirroring `OsmNodeP` / `OsmNodePT`).
struct LinkerNode {
    ilon: i32,
    ilat: i32,
    selev: i16,
    bits: u8,
    description: Option<Arc<[u8]>>,
    restrictions: Vec<RawRestriction>,
    links: Vec<usize>,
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
    fn is_transfer_node(&self) -> bool {
        self.description.is_none()
            && self.restrictions.is_empty()
            && (self.bits & BORDER_BIT) == 0
            && (self.bits & MULTI_WAY_BIT) == 0
            && self.links.len() == 2
    }

    #[inline]
    fn id64(&self) -> u64 {
        RawCoord::new(self.ilon, self.ilat).pack_id()
    }
}

struct LinkerEdge {
    source: usize,
    target: usize,
    description: Arc<[u8]>,
}

impl LinkerEdge {
    #[inline]
    fn other(&self, from: usize) -> usize {
        if self.source == from {
            self.target
        } else {
            self.source
        }
    }

    #[inline]
    fn is_reverse(&self, from: usize) -> bool {
        self.source != from
    }
}

/// Reusable scratch buffers hoisted across all micro-caches and nodes within a 5°×5° segment.
struct WriteNodeScratch {
    sorted: Vec<(u32, usize)>,
    node_buf: ByteWriter,
    internal_reverse: Vec<(u32, usize)>,
    chain: Vec<usize>,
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
    //    Pass 1 parses ways + relations and builds `used_nodes`.
    //    Pass 2 loads ONLY nodes referenced by kept ways (skipping ~90-95% of PBF nodes).
    let pass1_start = Instant::now();
    let mut pass1 = Pass1Collector::new(Arc::clone(&lookups), Arc::clone(&filter_profile));
    let node_blob_index = parse_pbf_file_pass1(&config.pbf_path, workers, &mut pass1)?;
    let pass1_pbf_ms = pass1_start.elapsed().as_secs_f64() * 1000.0;

    // Destructure & drop Pass-1 scratch before Pass 2 to minimize peak RAM
    let ways_parsed = pass1.ways_parsed;
    let relations_parsed = pass1.relations_parsed;
    let mut way_store = pass1.way_store;
    let mut way_unifier = pass1.way_unifier;
    let way_route_tags = pass1.way_route_tags;
    let way_extra_tags = pass1.way_extra_tags;
    let restrictions = pass1.restrictions;
    let used_nodes = pass1.used_nodes;
    drop(pass1.way_eval);
    drop(pass1.way_ld);
    drop(pass1.norm_buf);
    drop(pass1.tagname_buf);

    let pass2_start = Instant::now();
    let mut pass2 = Pass2Collector::new(&lookups, &used_nodes);
    parse_pbf_file_pass2(&config.pbf_path, node_blob_index, workers, &mut pass2)?;
    let pass2_pbf_ms = pass2_start.elapsed().as_secs_f64() * 1000.0;

    let nodes_parsed = pass2.nodes_parsed;
    let mut nodes = pass2.nodes;
    let nodes_kept = nodes.len() as u64;
    drop(pass2.node_unifier);
    drop(pass2.node_ld);
    drop(used_nodes);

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
                    way.relation_modified = true;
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
    let mut tile_nodes: BTreeMap<(i32, i32), Vec<i64>> = BTreeMap::new();
    for (&nid, node) in &nodes {
        let tk = tile_key_5x5(node.ilon, node.ilat);
        tile_nodes.entry(tk).or_default().push(nid);
    }

    let mut tile_ways: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
    let mut border_nids: HashSet<i64, FastBuildHasher> = HashSet::with_hasher(FastBuildHasher);
    let mut hit_tiles: Vec<(i32, i32)> = Vec::with_capacity(4);

    for (w_idx, way) in way_store.ways.iter().enumerate() {
        hit_tiles.clear();
        let mut prev_tk: Option<(i32, i32)> = None;
        let mut prev_nid: Option<i64> = None;

        for &nid in way_store.nodes_of(way) {
            let tk = nodes.get(&nid).map(|n| tile_key_5x5(n.ilon, n.ilat));
            if let Some(t) = tk
                && !hit_tiles.contains(&t)
            {
                hit_tiles.push(t);
            }
            if let (Some(pt), Some(pn)) = (prev_tk, prev_nid)
                && tk != Some(pt)
            {
                border_nids.insert(pn);
            }
            if let Some(t) = tk
                && prev_nid.is_some()
                && prev_tk != Some(t)
            {
                border_nids.insert(nid);
            }
            prev_tk = tk;
            prev_nid = Some(nid);
        }

        for &t in &hit_tiles {
            tile_ways.entry(t).or_default().push(w_idx);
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
        for (&tk, nids) in &mut tile_nodes {
            // Sort deterministically by nid so position disambiguation is reproducible
            nids.sort_unstable();
            let mut unifier = PositionUnifier::with_capacity(nids.len());
            let mut elev_type = 3u8;
            for &nid in nids.iter() {
                if let Some(node) = nodes.get_mut(&nid) {
                    node.selev = elev_provider.get_elevation(node.ilon, node.ilat);
                    if node.selev != i16::MIN {
                        elev_type = elev_provider.last_elevation_type;
                    }
                    unifier.unify(&mut node.ilon, &mut node.ilat);
                }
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
        let mut tile_entries: Vec<((i32, i32), &mut Vec<i64>)> = tile_nodes
            .iter_mut()
            .map(|(&tk, nids)| (tk, nids))
            .collect();
        for (_, nids) in &mut tile_entries {
            nids.sort_unstable();
        }
        let tile_slices: Vec<((i32, i32), &[i64])> = tile_entries
            .iter()
            .map(|(tk, nids)| (*tk, nids.as_slice()))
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
                        let (_, nids) = slices_ref[idx];
                        let mut unifier = PositionUnifier::with_capacity(nids.len());
                        let mut elev_type = 3u8;
                        let mut updates = Vec::with_capacity(nids.len());
                        for &nid in nids {
                            let rn = &nodes_ref[&nid];
                            let mut ilon = rn.ilon;
                            let mut ilat = rn.ilat;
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

        for (idx, (tk, nids)) in tile_slices.into_iter().enumerate() {
            let (elev_type, updates) = tile_results[idx]
                .lock()
                .unwrap()
                .take()
                .expect("tile PosUnifier result missing");
            tile_elev_type.insert(tk, elev_type);
            for (&nid, (ilon, ilat, selev)) in nids.iter().zip(updates) {
                if let Some(node) = nodes.get_mut(&nid) {
                    node.ilon = ilon;
                    node.ilat = ilat;
                    node.selev = selev;
                }
            }
        }
    }

    // Group turn restrictions by via_nid for fast attachment
    let restrictions_parsed = restrictions.len() as u64;
    let mut restrictions_by_via: HashMap<i64, Vec<RawRestriction>, FastBuildHasher> =
        HashMap::with_hasher(FastBuildHasher);
    for r in restrictions {
        restrictions_by_via.entry(r.via_nid).or_default().push(r);
    }

    let indexing_dem_ms = indexing_start.elapsed().as_secs_f64() * 1000.0;

    // 4. WayLinker pass: build 5°×5° .rd5 segment files (parallelized across independent segments)
    let linking_start = Instant::now();
    let bridge_idx = lookups.way.name_idx("bridge");
    let tunnel_idx = lookups.way.name_idx("tunnel");

    let creation_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);

    let jobs: Vec<((i32, i32), &[usize])> = tile_ways
        .iter()
        .map(|(&tk, way_indices)| (tk, way_indices.as_slice()))
        .collect();

    let mut segments_written = Vec::with_capacity(jobs.len());

    if jobs.len() <= 1 || workers <= 1 {
        let mut way_ld = lookups.way.new_lookup_data();
        let mut way_eval = WayEvaluator::new(Arc::clone(&filter_profile));
        let mut dup_targets: HashMap<usize, usize, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher);
        let mut link_scratch: Vec<usize> = Vec::with_capacity(16);
        let mut write_scratch = WriteNodeScratch::new();

        for (tk, way_indices) in jobs {
            if let Some(out_path) = compile_segment(
                tk,
                way_indices,
                &tile_nodes,
                &nodes,
                &way_store,
                &border_nids,
                &restrictions_by_via,
                &tile_elev_type,
                &lookups,
                bridge_idx,
                tunnel_idx,
                creation_ts,
                config,
                &mut way_ld,
                &mut way_eval,
                &mut dup_targets,
                &mut link_scratch,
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
            let border_nids_ref = &border_nids;
            let restrictions_ref = &restrictions_by_via;
            let tile_elev_ref = &tile_elev_type;
            let lookups_ref = &lookups;
            let filter_profile_ref = &filter_profile;

            for _ in 0..seg_workers {
                s.spawn(move || {
                    let mut way_ld = lookups_ref.way.new_lookup_data();
                    let mut way_eval = WayEvaluator::new(Arc::clone(filter_profile_ref));
                    let mut dup_targets: HashMap<usize, usize, FastBuildHasher> =
                        HashMap::with_hasher(FastBuildHasher);
                    let mut link_scratch: Vec<usize> = Vec::with_capacity(16);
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
                            border_nids_ref,
                            restrictions_ref,
                            tile_elev_ref,
                            lookups_ref,
                            bridge_idx,
                            tunnel_idx,
                            creation_ts,
                            config,
                            &mut way_ld,
                            &mut way_eval,
                            &mut dup_targets,
                            &mut link_scratch,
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
    way_indices: &[usize],
    tile_nodes: &BTreeMap<(i32, i32), Vec<i64>>,
    nodes: &HashMap<i64, RawNode, FastBuildHasher>,
    way_store: &WayStore,
    border_nids: &HashSet<i64, FastBuildHasher>,
    restrictions_by_via: &HashMap<i64, Vec<RawRestriction>, FastBuildHasher>,
    tile_elev_type: &HashMap<(i32, i32), u8, FastBuildHasher>,
    lookups: &LookupMetadata,
    bridge_idx: Option<usize>,
    tunnel_idx: Option<usize>,
    creation_ts: i64,
    config: &MapCreatorConfig,
    way_ld: &mut [i32],
    way_eval: &mut WayEvaluator,
    dup_targets: &mut HashMap<usize, usize, FastBuildHasher>,
    link_scratch: &mut Vec<usize>,
    write_scratch: &mut WriteNodeScratch,
) -> Result<Option<PathBuf>> {
    let Some(tile_nids) = tile_nodes.get(&(min_lon, min_lat)) else {
        return Ok(None);
    };

    // Preallocate for local tile nodes + modest border margin (not global `border_nids.len()`)
    let mut arena_nodes: Vec<LinkerNode> = Vec::with_capacity(tile_nids.len() + 256);
    let mut nid_to_idx: HashMap<i64, usize, FastBuildHasher> =
        HashMap::with_capacity_and_hasher(tile_nids.len() + 64, FastBuildHasher);

    // Insert all nodes owned by this tile
    for &nid in tile_nids {
        let rn = &nodes[&nid];
        let idx = arena_nodes.len();
        let mut bits = 0u8;
        if border_nids.contains(&nid) {
            bits |= BORDER_BIT;
        }
        let mut rests = restrictions_by_via.get(&nid).cloned().unwrap_or_default();
        for r in &mut rests {
            r.via_lon = rn.ilon;
            r.via_lat = rn.ilat;
        }
        arena_nodes.push(LinkerNode {
            ilon: rn.ilon,
            ilat: rn.ilat,
            selev: rn.selev,
            bits,
            description: rn.description.clone(),
            restrictions: rests,
            links: Vec::new(),
        });
        nid_to_idx.insert(nid, idx);
    }

    // Insert external border nodes referenced by ways touching this tile
    for &w_idx in way_indices {
        for &nid in way_store.nodes_of(&way_store.ways[w_idx]) {
            if !nid_to_idx.contains_key(&nid)
                && border_nids.contains(&nid)
                && let Some(rn) = nodes.get(&nid)
            {
                let idx = arena_nodes.len();
                arena_nodes.push(LinkerNode {
                    ilon: rn.ilon,
                    ilat: rn.ilat,
                    selev: rn.selev,
                    bits: BORDER_BIT,
                    description: rn.description.clone(),
                    restrictions: Vec::new(),
                    links: Vec::new(),
                });
                nid_to_idx.insert(nid, idx);
            }
        }
    }

    let mut arena_edges: Vec<LinkerEdge> = Vec::with_capacity(way_indices.len() * 4);

    // Link ways (WayLinker.nextWay)
    for &w_idx in way_indices {
        let way = &way_store.ways[w_idx];
        // Ways already passed `filter_profile` in Pass 1; only re-evaluate if RelationMerger mutated tags
        if way.relation_modified {
            let fwd = way_eval.evaluate(false, &way.description);
            let rev = way_eval.inverse_builtins();
            if fwd.cost_factor >= 10_000.0 && rev.cost_factor >= 10_000.0 {
                continue;
            }
        }

        lookups.way.decode(way_ld, false, &way.description);
        let mut way_bits = 0u8;
        let is_bridge = bridge_idx.is_some_and(|i| way_ld[i] == 2);
        let is_tunnel = tunnel_idx.is_some_and(|i| way_ld[i] == 2);
        if !is_bridge {
            way_bits |= NO_BRIDGE_BIT;
        }
        if !is_tunnel {
            way_bits |= NO_TUNNEL_BIT;
        }

        let mut prev_idx: Option<usize> = None;
        for &nid in way_store.nodes_of(way) {
            let cur_idx = nid_to_idx.get(&nid).copied();
            if let (Some(n1), Some(n2)) = (prev_idx, cur_idx)
                && n1 != n2
            {
                // Resolve turn restrictions on both ends
                resolve_restriction(&mut arena_nodes, n1, n2, way.wid, true);
                resolve_restriction(&mut arena_nodes, n2, n1, way.wid, false);

                let edge_idx = arena_edges.len();
                arena_edges.push(LinkerEdge {
                    source: n1,
                    target: n2,
                    description: Arc::clone(&way.description),
                });
                arena_nodes[n1].links.push(edge_idx);
                arena_nodes[n2].links.push(edge_idx);

                let c1_lon = arena_nodes[n1].ilon / CELL_SIZE;
                let c1_lat = arena_nodes[n1].ilat / CELL_SIZE;
                let c2_lon = arena_nodes[n2].ilon / CELL_SIZE;
                let c2_lat = arena_nodes[n2].ilat / CELL_SIZE;
                if c1_lon != c2_lon || c1_lat != c2_lat {
                    arena_nodes[n2].inc_way_count();
                }
            }
            if let Some(n2) = cur_idx {
                arena_nodes[n2].bits |= way_bits;
                arena_nodes[n2].inc_way_count();
            }
            prev_idx = cur_idx;
        }
    }

    // Cleanup duplicate targets (OsmNodeP.checkDuplicateTargets) using hoisted scratch buffers
    for n_idx in 0..arena_nodes.len() {
        if arena_nodes[n_idx].links.is_empty() || arena_nodes[n_idx].is_transfer_node() {
            continue;
        }
        check_duplicate_targets(
            &mut arena_nodes,
            &arena_edges,
            n_idx,
            dup_targets,
            link_scratch,
        );
    }

    // Bucket non-transfer nodes into 25 (1°×1°) tiles × 1024 (1/32°×1/32°) micro-caches
    let max_lon = min_lon + 5_000_000;
    let max_lat = min_lat + 5_000_000;
    let mut seg_lists: [Vec<usize>; 25] = std::array::from_fn(|_| Vec::new());

    for (n_idx, n) in arena_nodes.iter().enumerate() {
        if n.links.is_empty() || n.is_transfer_node() {
            continue;
        }
        if n.ilon < min_lon || n.ilon >= max_lon || n.ilat < min_lat || n.ilat >= max_lat {
            continue;
        }
        let lon_deg = ((n.ilon - min_lon) / 1_000_000) as usize;
        let lat_deg = ((n.ilat - min_lat) / 1_000_000) as usize;
        seg_lists[lon_deg * 5 + lat_deg].push(n_idx);
    }

    let ncaches = (DIVISOR * DIVISOR) as usize;
    let mut rd5_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);

    for lon_deg in 0..5usize {
        for lat_deg in 0..5usize {
            let tile_idx = lon_deg * 5 + lat_deg;
            if seg_lists[tile_idx].is_empty() {
                continue;
            }

            let mut sub_lists: Vec<Vec<usize>> = vec![Vec::new(); ncaches];
            for &n_idx in &seg_lists[tile_idx] {
                let n = &arena_nodes[n_idx];
                let sub_lon = (n.ilon - min_lon) / CELL_SIZE - DIVISOR * (lon_deg as i32);
                let sub_lat = (n.ilat - min_lat) / CELL_SIZE - DIVISOR * (lat_deg as i32);
                let si = (sub_lat * DIVISOR + sub_lon) as usize;
                sub_lists[si].push(n_idx);
            }

            let mut encoded_subs: Vec<Option<Vec<u8>>> = vec![None; ncaches];
            for (si, sub_nodes) in sub_lists.iter().enumerate() {
                if sub_nodes.is_empty() {
                    continue;
                }
                let first = &arena_nodes[sub_nodes[0]];
                let lon_idx_div = first.ilon / CELL_SIZE;
                let lat_idx_div = first.ilat / CELL_SIZE;
                let mut builder = MicroCacheBuilder::new(lon_idx_div, lat_idx_div, DIVISOR);
                let lon_base = lon_idx_div * CELL_SIZE;
                let lat_base = lat_idx_div * CELL_SIZE;

                // Sort nodes by 30-bit Morton shrink_id (preserving last-wins dedup on degenerate ties)
                write_scratch.sorted.clear();
                for &n_idx in sub_nodes {
                    let id64 = arena_nodes[n_idx].id64();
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
                        &arena_edges,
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
        lookups.lookup_version,
        lookups.lookup_minor_version,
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
fn resolve_restriction(nodes: &mut [LinkerNode], n1: usize, n2: usize, wid: i64, check_from: bool) {
    if nodes[n2].restrictions.is_empty() {
        return;
    }
    let n1_lon = nodes[n1].ilon;
    let n1_lat = nodes[n1].ilat;
    let mut mark_n1_survivor = false;

    for r in &mut nodes[n2].restrictions {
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
        nodes[n1].bits |= DP_SURVIVOR_BIT;
    }
}

fn walk_transfer_chain(
    nodes: &[LinkerNode],
    edges: &[LinkerEdge],
    start_idx: usize,
    edge0: usize,
    mut chain: Option<&mut Vec<usize>>,
) -> Option<usize> {
    let mut cur_edge = Some(edge0);
    let mut origin = start_idx;
    let mut steps = 0usize;
    while let Some(ei) = cur_edge {
        steps += 1;
        if steps > 100_000 {
            return None;
        }
        let target = edges[ei].other(origin);
        if let Some(c) = chain.as_deref_mut() {
            c.push(target);
        }
        if !nodes[target].is_transfer_node() {
            return Some(target);
        }
        cur_edge = nodes[target]
            .links
            .iter()
            .copied()
            .find(|&next_e| edges[next_e].other(target) != origin);
        origin = target;
    }
    None
}

fn check_duplicate_targets(
    nodes: &mut [LinkerNode],
    edges: &[LinkerEdge],
    start_idx: usize,
    targets: &mut HashMap<usize, usize, FastBuildHasher>,
    link_scratch: &mut Vec<usize>,
) {
    targets.clear();
    link_scratch.clear();
    link_scratch.extend_from_slice(&nodes[start_idx].links);

    for &edge0 in link_scratch.iter() {
        let Some(target) = walk_transfer_chain(nodes, edges, start_idx, edge0, None) else {
            continue;
        };
        if let Some(old_edge) = targets.insert(target, edge0) {
            unify_duplicate_link(nodes, edges, start_idx, old_edge);
            unify_duplicate_link(nodes, edges, start_idx, edge0);
        }
    }
}

fn unify_duplicate_link(
    nodes: &mut [LinkerNode],
    edges: &[LinkerEdge],
    from: usize,
    edge_idx: usize,
) {
    if edges[edge_idx].is_reverse(from) {
        return;
    }
    let t = edges[edge_idx].other(from);
    if nodes[t].is_transfer_node() {
        nodes[t].inc_way_count();
    }
}

/// Serializes one network node into MicroCache2's uncompressed node format
/// (exact port of `OsmNodeP.writeNodeData2`) using hoisted scratch buffers.
fn write_node_data2(
    nodes: &[LinkerNode],
    edges: &[LinkerEdge],
    n_idx: usize,
    lon_base: i32,
    lat_base: i32,
    builder: &MicroCacheBuilder,
    scratch: &mut WriteNodeScratch,
) -> bool {
    let node = &nodes[n_idx];
    let w = &mut scratch.node_buf;

    // 1. Turn restrictions
    for r in &node.restrictions {
        if r.is_valid() && r.from_lon != 0 && r.to_lon != 0 {
            w.write_bool(true);
            w.write_i16(r.exceptions);
            w.write_bool(r.is_positive());
            w.write_i32(r.from_lon);
            w.write_i32(r.from_lat);
            w.write_i32(r.to_lon);
            w.write_i32(r.to_lat);
        }
    }
    w.write_bool(false);

    // 2. Elevation & node tags
    w.write_i16(node.get_selev());
    w.write_var_bytes(node.description.as_deref());

    let mut has_links = false;
    scratch.internal_reverse.clear();

    for &edge0 in &node.links {
        scratch.chain.clear();
        scratch.chain.push(n_idx);
        let Some(target) =
            walk_transfer_chain(nodes, edges, n_idx, edge0, Some(&mut scratch.chain))
        else {
            continue;
        };
        if target == n_idx {
            continue;
        }
        has_links = true;

        let is_reverse = edges[edge0].is_reverse(n_idx);
        let target_node = &nodes[target];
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
        w.write_mode_and_desc(is_reverse, Some(&edges[edge0].description));

        // Write DP-filtered geometry for forward links with intermediate transfer nodes
        if !is_reverse && scratch.chain.len() > 2 {
            scratch.dp_pts.clear();
            for &idx in &scratch.chain {
                scratch.dp_pts.push(DpPoint {
                    ilon: nodes[idx].ilon,
                    ilat: nodes[idx].ilat,
                    survivor: (nodes[idx].bits & DP_SURVIVOR_BIT) != 0,
                });
            }
            dp_filter_with_stack(&mut scratch.dp_pts, &mut scratch.dp_stack);

            let mut prev_lon = node.ilon;
            let mut prev_lat = node.ilat;
            let mut prev_selev = node.get_selev();
            for i in 1..(scratch.chain.len() - 1) {
                if scratch.dp_pts[i].survivor {
                    let tn = &nodes[scratch.chain[i]];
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
        let tn = &nodes[target];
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
    fn except_bit_matches_semicolon_delimited_tokens_only() {
        assert_eq!(except_bit("bicycle", 0, "no_bicycle"), 0);
        assert_eq!(except_bit("bicycle", 0, "motorbicycle"), 0);
        assert_eq!(except_bit("bicycle", 0, "motorcar; bicycle"), 1);
        assert_eq!(except_bit("motorcar", 1, "motorcar; bicycle"), 2);
    }
}

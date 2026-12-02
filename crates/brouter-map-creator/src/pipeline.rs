//! End-to-end OSM `.pbf` + DEM (`.bef`/`.hgt`) -> `.rd5` segment compiler
//! matching `OsmCutter`, `RelationMerger`, `WayCutter5`, `PosUnifier`, and `WayLinker`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_codec::{MicroCache, MicroCacheBuilder};
use brouter_expressions::{CompiledProfile, LookupMetadata, WayEvaluator};
use brouter_mapaccess::rd5_diff::write_rd5_container_with_minor;
use brouter_mapaccess::segment_base_name;
use brouter_util::{ByteArrayUnifier, ByteWriter, RawCoord, calc_angle};
use tracing::info;

use crate::dp_filter::{DpPoint, dp_filter};
use crate::elevation::ElevationProvider;
use crate::error::{MapCreatorError, Result};
use crate::pbf::{ParsedRelation, PbfVisitor, parse_pbf_file};

const NO_BRIDGE_BIT: u8 = 1;
const NO_TUNNEL_BIT: u8 = 2;
const BORDER_BIT: u8 = 4;
const ANY_WAY_BIT: u8 = 16;
const MULTI_WAY_BIT: u8 = 32;
const DP_SURVIVOR_BIT: u8 = 64;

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
}

#[derive(Debug, Clone)]
struct RawNode {
    ilon: i32,
    ilat: i32,
    selev: i16,
    description: Option<Arc<[u8]>>,
}

#[derive(Debug, Clone)]
struct RawWay {
    wid: i64,
    nodes: Vec<i64>,
    description: Arc<[u8]>,
}

#[derive(Debug, Clone)]
struct RawRestriction {
    restriction_key: String,
    restriction: String,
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
    bad_way_match: bool,
}

impl RawRestriction {
    fn is_positive(&self) -> bool {
        self.restriction.starts_with("only_")
    }

    fn is_valid(&self) -> bool {
        let valid = self.from_lon != 0
            && self.to_lon != 0
            && (self.restriction.starts_with("only_") || self.restriction.starts_with("no_"))
            && !self.restriction.contains("on_red");
        let _ = self.bad_way_match;
        let _ = self.check_geometry();
        valid && self.restriction_key == "restriction"
    }

    fn check_geometry(&self) -> bool {
        let a = calc_angle(
            self.from_lon,
            self.from_lat,
            self.via_lon,
            self.via_lat,
            self.to_lon,
            self.to_lat,
        )
        .angle_deg;
        let mut t = if let Some(s) = self.restriction.strip_prefix("only_") {
            s
        } else if let Some(s) = self.restriction.strip_prefix("no_") {
            s
        } else {
            return false;
        };
        if self.restriction_key.ends_with(":conditional") {
            if let Some(idx) = t.find('@') {
                t = t[..idx].trim();
            }
        }
        match t {
            "left_turn" => a < -5.0 && a > -175.0,
            "right_turn" => a > 5.0 && a < 175.0,
            "straight_on" => a > -85.0 && a < 85.0,
            "u_turn" => !(-95.0..=95.0).contains(&a),
            "entry" | "exit" => true,
            _ => false,
        }
    }
}

struct CutCollector {
    lookups: Arc<LookupMetadata>,
    way_eval: WayEvaluator,
    node_ld: Vec<i32>,
    way_ld: Vec<i32>,
    node_unifier: ByteArrayUnifier,
    way_unifier: ByteArrayUnifier,

    nodes: HashMap<i64, RawNode>,
    ways: Vec<RawWay>,
    used_nodes: HashSet<i64>,
    /// Route relation tags: `(tag_name, value_index)` -> set of way IDs.
    route_sets: HashMap<(String, i32), HashSet<i64>>,
    route_ways_all: HashSet<i64>,
    /// Extra relation tags like `cycle_highway=yes`.
    extra_route_tags: HashMap<(String, i32), HashSet<i64>>,
    restrictions: Vec<RawRestriction>,

    nodes_parsed: u64,
    ways_parsed: u64,
    relations_parsed: u64,
}

impl CutCollector {
    fn new(lookups: Arc<LookupMetadata>, filter_profile: Arc<CompiledProfile>) -> Self {
        let node_ld = lookups.node.new_lookup_data();
        let way_ld = lookups.way.new_lookup_data();
        Self {
            lookups,
            way_eval: WayEvaluator::new(filter_profile),
            node_ld,
            way_ld,
            node_unifier: ByteArrayUnifier::new(),
            way_unifier: ByteArrayUnifier::new(),
            nodes: HashMap::new(),
            ways: Vec::new(),
            used_nodes: HashSet::new(),
            route_sets: HashMap::new(),
            route_ways_all: HashSet::new(),
            extra_route_tags: HashMap::new(),
            restrictions: Vec::new(),
            nodes_parsed: 0,
            ways_parsed: 0,
            relations_parsed: 0,
        }
    }
}

/// Applies BRouter's `OsmCutter.generatePseudoTags` rewrites (`access=unknown`, `surface=concrete:*`).
fn generate_pseudo_tags(tags: &[(String, String)], out: &mut Vec<(String, String)>) {
    out.clear();
    let mut has_concrete = false;
    let mut derived_concrete: Option<String> = None;

    for (k, v) in tags {
        if k == "access" && v == "unknown" {
            out.push((k.clone(), "value_unknown".to_owned()));
            continue;
        }
        if k == "concrete" {
            has_concrete = true;
        }
        if k == "surface" {
            if let Some(rest) = v.strip_prefix("concrete:") {
                derived_concrete = Some(rest.to_owned());
            }
        }
        out.push((k.clone(), v.clone()));
    }
    if !has_concrete {
        if let Some(c) = derived_concrete {
            out.push(("concrete".to_owned(), c));
        }
    }
}

fn except_bit(tag: &str, bitpos: u8, s: &str) -> i16 {
    if s.contains(tag) {
        1i16 << bitpos
    } else {
        0
    }
}

impl PbfVisitor for CutCollector {
    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(String, String)]) -> Result<()> {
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
            let mut pseudo = Vec::with_capacity(tags.len() + 1);
            generate_pseudo_tags(tags, &mut pseudo);
            self.node_ld.fill(0);
            for (k, v) in &pseudo {
                self.lookups.node.add_tag_to_data(k, v, &mut self.node_ld);
            }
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

    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(String, String)]) -> Result<()> {
        self.ways_parsed += 1;
        if tags.is_empty() || node_ids.len() < 2 {
            return Ok(());
        }

        let mut pseudo = Vec::with_capacity(tags.len() + 1);
        generate_pseudo_tags(tags, &mut pseudo);
        self.way_ld.fill(0);
        for (k, v) in &pseudo {
            let norm_v = if v.contains(' ') {
                v.replace(' ', "_")
            } else {
                v.clone()
            };
            self.lookups.way.add_tag_to_data(k, &norm_v, &mut self.way_ld);
        }

        let Some(encoded) = self.lookups.way.encode(&self.way_ld) else {
            return Ok(());
        };
        let desc = self.way_unifier.unify(&encoded);

        // Filter way according to filter profile (e.g. all.brf)
        let fwd = self.way_eval.evaluate(false, &desc);
        let rev = self.way_eval.evaluate(true, &desc);
        if fwd.cost_factor >= 10_000.0 && rev.cost_factor >= 10_000.0 {
            return Ok(());
        }

        for &nid in node_ids {
            self.used_nodes.insert(nid);
        }
        self.ways.push(RawWay {
            wid: id,
            nodes: node_ids.to_vec(),
            description: desc,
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

        for (k, v) in rel.tags {
            match k.as_str() {
                "route" => route = Some(v.as_str()),
                "network" => network = v.as_str(),
                "state" => state = v.as_str(),
                "type" => rel_type = Some(v.as_str()),
                "except" => except = Some(v.as_str()),
                "cycle_highway" if v == "yes" => cycle_highway = true,
                _ => {}
            }
        }

        // Route relation (OsmCutter.nextRelation + RelationMerger.init)
        if let Some(r) = route {
            let val = if state == "proposed" { 3 } else { 2 };
            let tagname = format!("route_{r}_{network}");
            if self.lookups.way.name_idx(&tagname).is_some() {
                let set = self.route_sets.entry((tagname, val)).or_default();
                for &wid in rel.way_ids {
                    set.insert(wid);
                    self.route_ways_all.insert(wid);
                }
            }
            if val == 2 && cycle_highway {
                if let Some(name_idx) = self.lookups.way.name_idx("cycle_highway") {
                    if let Some(val_idx) = self.lookups.way.value_idx(name_idx, "yes") {
                        if val_idx > 1 {
                            let set = self
                                .extra_route_tags
                                .entry(("cycle_highway".to_owned(), val_idx as i32))
                                .or_default();
                            for &wid in rel.way_ids {
                                set.insert(wid);
                            }
                        }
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

            let single_via = rel.via_nids.len() == 1
                && rel.from_wids.len() == 1
                && rel.to_wids.len() == 1;

            for (k, v) in rel.tags {
                if !(k == "restriction" || k.starts_with("restriction:")) {
                    continue;
                }
                if single_via {
                    self.restrictions.push(RawRestriction {
                        restriction_key: k.clone(),
                        restriction: v.clone(),
                        exceptions,
                        from_wid: rel.from_wids[0],
                        to_wid: rel.to_wids[0],
                        via_nid: rel.via_nids[0],
                        via_lon: 0,
                        via_lat: 0,
                        from_lon: 0,
                        from_lat: 0,
                        to_lon: 0,
                        to_lat: 0,
                        bad_way_match: false,
                    });
                } else {
                    // Multi-via or incomplete restriction: keep placeholder so via node is not collapsed
                    for &via_nid in rel.via_nids {
                        self.restrictions.push(RawRestriction {
                            restriction_key: k.clone(),
                            restriction: v.clone(),
                            exceptions,
                            from_wid: 0,
                            to_wid: 0,
                            via_nid,
                            via_lon: 0,
                            via_lat: 0,
                            from_lon: 0,
                            from_lat: 0,
                            to_lon: 0,
                            to_lat: 0,
                            bad_way_match: true,
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

/// Unique position table per 5°×5° tile matching `PosUnifier.findUniquePos`.
struct PositionUnifier {
    slots: Vec<HashSet<u64>>,
}

impl PositionUnifier {
    fn new() -> Self {
        Self {
            slots: vec![HashSet::new(); 2500],
        }
    }

    fn check_add(&mut self, ilon: i32, ilat: i32) -> bool {
        let slot = (((ilon % 5_000_000) / 100_000) * 50 + ((ilat % 5_000_000) / 100_000)) as usize;
        let id = RawCoord::new(ilon, ilat).pack_id();
        self.slots[slot].insert(id)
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

#[inline]
fn tile_key_5x5(ilon: i32, ilat: i32) -> (i32, i32) {
    ((ilon / 5_000_000) * 5_000_000, (ilat / 5_000_000) * 5_000_000)
}

/// Compiles an OSM `.pbf` file (plus optional DEM `.bef`/`.hgt` directory) into 5°×5° `.rd5` segments.
pub fn build_segments(config: &MapCreatorConfig) -> Result<BuildStats> {
    fs::create_dir_all(&config.output_dir)?;

    let lookups = Arc::new(LookupMetadata::from_file(&config.lookups_path)?);
    let empty_params = HashMap::new();
    let filter_profile = Arc::new(CompiledProfile::from_file(
        &config.filter_profile_path,
        Arc::clone(&lookups),
        &empty_params,
    )?);

    // 1. Parse PBF & filter ways (OsmCutter)
    let mut collector = CutCollector::new(Arc::clone(&lookups), Arc::clone(&filter_profile));
    parse_pbf_file(&config.pbf_path, &mut collector)?;

    info!(
        nodes = collector.nodes_parsed,
        ways = collector.ways_parsed,
        kept_ways = collector.ways.len(),
        relations = collector.relations_parsed,
        restrictions = collector.restrictions.len(),
        "parsed PBF"
    );

    // Retain only nodes referenced by kept ways (NodeFilter)
    collector.nodes.retain(|nid, _| collector.used_nodes.contains(nid));
    let nodes_kept = collector.nodes.len() as u64;

    // 2. Merge route relations into way tag vectors (RelationMerger)
    if !collector.route_ways_all.is_empty() {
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
        for way in &mut collector.ways {
            if !collector.route_ways_all.contains(&way.wid) {
                continue;
            }
            let mut ok = true;
            if let Some(re) = report_eval.as_mut() {
                let r = re.evaluate(false, &way.description);
                if r.cost_factor >= 10_000.0 {
                    if let Some(ce) = check_eval.as_mut() {
                        let c = ce.evaluate(false, &way.description);
                        ok = c.cost_factor < 10_000.0;
                    }
                }
            }
            if !ok {
                continue;
            }
            lookups.way.decode(&mut ld, false, &way.description);
            for ((tagname, val), set) in &collector.route_sets {
                if set.contains(&way.wid) {
                    lookups.way.add_smallest_value_index(tagname, *val, &mut ld);
                }
            }
            for ((tagname, val), set) in &collector.extra_route_tags {
                if set.contains(&way.wid) {
                    lookups.way.set_value_index(tagname, *val, &mut ld);
                }
            }
            if let Some(enc) = lookups.way.encode(&ld) {
                way.description = collector.way_unifier.unify(&enc);
            }
        }
    }

    // 3. Assign nodes to 5°×5° tiles, detect border nodes, add DEM elevation & unify positions (WayCutter5 + PosUnifier)
    let mut node_tile: HashMap<i64, (i32, i32)> = HashMap::with_capacity(collector.nodes.len());
    let mut tile_nodes: BTreeMap<(i32, i32), Vec<i64>> = BTreeMap::new();
    for (&nid, node) in &collector.nodes {
        let tk = tile_key_5x5(node.ilon, node.ilat);
        node_tile.insert(nid, tk);
        tile_nodes.entry(tk).or_default().push(nid);
    }

    let mut tile_ways: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
    let mut border_nids: HashSet<i64> = HashSet::new();

    for (w_idx, way) in collector.ways.iter().enumerate() {
        let mut hit_tiles: Vec<(i32, i32)> = Vec::new();
        let mut prev_tk: Option<(i32, i32)> = None;
        let mut prev_nid: Option<i64> = None;

        for &nid in &way.nodes {
            let tk = node_tile.get(&nid).copied();
            if let Some(t) = tk {
                if !hit_tiles.contains(&t) {
                    hit_tiles.push(t);
                }
            }
            if let (Some(pt), Some(pn)) = (prev_tk, prev_nid) {
                if tk != Some(pt) {
                    border_nids.insert(pn);
                }
            }
            if let Some(t) = tk {
                if prev_nid.is_some() && prev_tk != Some(t) {
                    border_nids.insert(nid);
                }
            }
            prev_tk = tk;
            prev_nid = Some(nid);
        }

        for t in hit_tiles {
            tile_ways.entry(t).or_default().push(w_idx);
        }
    }

    // PosUnifier pass: DEM elevation + unique positions per 5°×5° tile
    let mut elev_provider = ElevationProvider::new(
        config.elevation_dir.clone(),
        config.elevation_fallback_dir.clone(),
    );
    let mut tile_elev_type: HashMap<(i32, i32), u8> = HashMap::new();

    for (&tk, nids) in &mut tile_nodes {
        // Sort deterministically by nid so position disambiguation is reproducible
        nids.sort_unstable();
        let mut unifier = PositionUnifier::new();
        let mut elev_type = 3u8;
        for &nid in nids.iter() {
            if let Some(node) = collector.nodes.get_mut(&nid) {
                node.selev = elev_provider.get_elevation(node.ilon, node.ilat);
                if node.selev != i16::MIN {
                    elev_type = elev_provider.last_elevation_type;
                }
                unifier.unify(&mut node.ilon, &mut node.ilat);
            }
        }
        tile_elev_type.insert(tk, elev_type);
    }

    // Group turn restrictions by via_nid for fast attachment
    let mut restrictions_by_via: HashMap<i64, Vec<RawRestriction>> = HashMap::new();
    for r in collector.restrictions {
        restrictions_by_via.entry(r.via_nid).or_default().push(r);
    }

    // 4. WayLinker pass: build 5°×5° .rd5 segment files
    let bridge_idx = lookups.way.name_idx("bridge");
    let tunnel_idx = lookups.way.name_idx("tunnel");
    let mut way_ld = lookups.way.new_lookup_data();
    let mut way_eval = WayEvaluator::new(Arc::clone(&filter_profile));

    let creation_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);

    let mut segments_written = Vec::new();

    for (&(min_lon, min_lat), way_indices) in &tile_ways {
        let Some(tile_nids) = tile_nodes.get(&(min_lon, min_lat)) else {
            continue;
        };

        let mut arena_nodes: Vec<LinkerNode> = Vec::with_capacity(tile_nids.len() + border_nids.len());
        let mut nid_to_idx: HashMap<i64, usize> = HashMap::with_capacity(tile_nids.len() + 64);

        // Insert all nodes owned by this tile
        for &nid in tile_nids {
            let rn = &collector.nodes[&nid];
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
            for &nid in &collector.ways[w_idx].nodes {
                if !nid_to_idx.contains_key(&nid) && border_nids.contains(&nid) {
                    if let Some(rn) = collector.nodes.get(&nid) {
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
        }

        let mut arena_edges: Vec<LinkerEdge> = Vec::with_capacity(way_indices.len() * 4);

        // Link ways (WayLinker.nextWay)
        for &w_idx in way_indices {
            let way = &collector.ways[w_idx];
            let fwd = way_eval.evaluate(false, &way.description);
            let rev = way_eval.evaluate(true, &way.description);
            if fwd.cost_factor >= 10_000.0 && rev.cost_factor >= 10_000.0 {
                continue;
            }

            lookups.way.decode(&mut way_ld, false, &way.description);
            let mut way_bits = 0u8;
            let is_bridge = bridge_idx.is_some_and(|i| way_ld[i] == 2);
            let is_tunnel = tunnel_idx.is_some_and(|i| way_ld[i] == 2);
            if !is_bridge {
                way_bits |= NO_BRIDGE_BIT;
            }
            if !is_tunnel {
                way_bits |= NO_TUNNEL_BIT;
            }

            let first_nid = way.nodes.first().copied();
            let last_nid = way.nodes.last().copied();
            let first_idx = first_nid.and_then(|id| nid_to_idx.get(&id).copied());
            let last_idx = last_nid.and_then(|id| nid_to_idx.get(&id).copied());

            let mut prev_idx: Option<usize> = None;
            for &nid in &way.nodes {
                let cur_idx = nid_to_idx.get(&nid).copied();
                if let (Some(n1), Some(n2)) = (prev_idx, cur_idx) {
                    if n1 != n2 {
                        // Resolve turn restrictions on both ends
                        resolve_restriction(&mut arena_nodes, n1, n2, way.wid, true, first_idx, last_idx);
                        resolve_restriction(&mut arena_nodes, n2, n1, way.wid, false, first_idx, last_idx);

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
                }
                if let Some(n2) = cur_idx {
                    arena_nodes[n2].bits |= way_bits;
                    arena_nodes[n2].inc_way_count();
                }
                prev_idx = cur_idx;
            }
        }

        // Cleanup duplicate targets (OsmNodeP.checkDuplicateTargets)
        for n_idx in 0..arena_nodes.len() {
            if arena_nodes[n_idx].links.is_empty() || arena_nodes[n_idx].is_transfer_node() {
                continue;
            }
            check_duplicate_targets(&mut arena_nodes, &arena_edges, n_idx);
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

                    // Sort nodes by 30-bit Morton shrink_id
                    let mut sorted: BTreeMap<u32, usize> = BTreeMap::new();
                    for &n_idx in sub_nodes {
                        let id64 = arena_nodes[n_idx].id64();
                        let shrink = builder.shrink_id(id64);
                        sorted.insert(shrink, n_idx);
                    }

                    let mut node_buf = ByteWriter::with_capacity(256);
                    for (&shrink_id, &n_idx) in &sorted {
                        node_buf.clear();
                        if write_node_data2(
                            &arena_nodes,
                            &arena_edges,
                            n_idx,
                            lon_base,
                            lat_base,
                            &builder,
                            &mut node_buf,
                        ) {
                            builder.push_raw_node(shrink_id, node_buf.as_slice());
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

        let elev_type = tile_elev_type.get(&(min_lon, min_lat)).copied().unwrap_or(3);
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
        segments_written.push(out_path);
    }

    Ok(BuildStats {
        nodes_parsed: collector.nodes_parsed,
        nodes_kept,
        ways_parsed: collector.ways_parsed,
        ways_kept: collector.ways.len() as u64,
        relations_parsed: collector.relations_parsed,
        restrictions_parsed: restrictions_by_via.values().map(|v| v.len() as u64).sum(),
        segments_written,
    })
}

fn resolve_restriction(
    nodes: &mut [LinkerNode],
    n1: usize,
    n2: usize,
    wid: i64,
    check_from: bool,
    first_idx: Option<usize>,
    last_idx: Option<usize>,
) {
    if nodes[n2].restrictions.is_empty() {
        return;
    }
    let n1_lon = nodes[n1].ilon;
    let n1_lat = nodes[n1].ilat;
    let is_end = first_idx == Some(n2) || last_idx == Some(n2);
    let mut mark_n1_survivor = false;

    for r in &mut nodes[n2].restrictions {
        if r.from_wid == wid && (r.from_lon == 0 || check_from) {
            r.from_lon = n1_lon;
            r.from_lat = n1_lat;
            mark_n1_survivor = true;
            if !is_end {
                r.bad_way_match = true;
            }
        }
        if r.to_wid == wid && (r.to_lon == 0 || !check_from) {
            r.to_lon = n1_lon;
            r.to_lat = n1_lat;
            mark_n1_survivor = true;
            if !is_end {
                r.bad_way_match = true;
            }
        }
    }
    if mark_n1_survivor {
        nodes[n1].bits |= DP_SURVIVOR_BIT;
    }
}

fn check_duplicate_targets(nodes: &mut [LinkerNode], edges: &[LinkerEdge], start_idx: usize) {
    let mut targets: HashMap<usize, usize> = HashMap::new();
    let link_list = nodes[start_idx].links.clone();

    for edge0 in link_list {
        let mut cur_edge = Some(edge0);
        let mut origin = start_idx;
        let mut target = start_idx;
        let mut steps = 0usize;

        while let Some(ei) = cur_edge {
            steps += 1;
            if steps > 100_000 {
                cur_edge = None;
                break;
            }
            target = edges[ei].other(origin);
            if !nodes[target].is_transfer_node() {
                break;
            }
            cur_edge = nodes[target]
                .links
                .iter()
                .copied()
                .find(|&next_e| edges[next_e].other(target) != origin);
            origin = target;
        }
        if cur_edge.is_none() {
            continue;
        }
        if let Some(old_edge) = targets.insert(target, edge0) {
            unify_duplicate_link(nodes, edges, start_idx, old_edge);
            unify_duplicate_link(nodes, edges, start_idx, edge0);
        }
    }
}

fn unify_duplicate_link(nodes: &mut [LinkerNode], edges: &[LinkerEdge], from: usize, edge_idx: usize) {
    if edges[edge_idx].is_reverse(from) {
        return;
    }
    let t = edges[edge_idx].other(from);
    if nodes[t].is_transfer_node() {
        nodes[t].inc_way_count();
    }
}

/// Serializes one network node into MicroCache2's uncompressed node format
/// (exact port of `OsmNodeP.writeNodeData2`).
fn write_node_data2(
    nodes: &[LinkerNode],
    edges: &[LinkerEdge],
    n_idx: usize,
    lon_base: i32,
    lat_base: i32,
    builder: &MicroCacheBuilder,
    w: &mut ByteWriter,
) -> bool {
    let node = &nodes[n_idx];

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
    let mut internal_reverse: Vec<usize> = Vec::new();
    let mut chain: Vec<usize> = Vec::with_capacity(16);

    for &edge0 in &node.links {
        chain.clear();
        chain.push(n_idx);

        let mut cur_edge = Some(edge0);
        let mut origin = n_idx;
        let mut target = n_idx;
        let mut steps = 0usize;

        while let Some(ei) = cur_edge {
            steps += 1;
            if steps > 100_000 {
                cur_edge = None;
                break;
            }
            target = edges[ei].other(origin);
            chain.push(target);

            if !nodes[target].is_transfer_node() {
                break;
            }
            cur_edge = nodes[target]
                .links
                .iter()
                .copied()
                .find(|&next_e| edges[next_e].other(target) != origin);
            origin = target;
        }
        if cur_edge.is_none() || target == n_idx {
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
            internal_reverse.push(target);
            continue;
        }

        let size_offset = w.write_size_placeholder();
        w.write_var_i32(target_node.ilon - node.ilon);
        w.write_var_i32(target_node.ilat - node.ilat);
        w.write_mode_and_desc(is_reverse, Some(&edges[edge0].description));

        // Write DP-filtered geometry for forward links with intermediate transfer nodes
        if !is_reverse && chain.len() > 2 {
            let mut pts: Vec<DpPoint> = chain
                .iter()
                .map(|&idx| DpPoint {
                    ilon: nodes[idx].ilon,
                    ilat: nodes[idx].ilat,
                    survivor: (nodes[idx].bits & DP_SURVIVOR_BIT) != 0,
                })
                .collect();
            dp_filter(&mut pts);

            let mut prev_lon = node.ilon;
            let mut prev_lat = node.ilat;
            let mut prev_selev = node.get_selev();
            for i in 1..(chain.len() - 1) {
                if pts[i].survivor {
                    let tn = &nodes[chain[i]];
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
    internal_reverse.sort_by(|&a, &b| {
        let sa = builder.shrink_id(nodes[a].id64());
        let sb = builder.shrink_id(nodes[b].id64());
        sb.cmp(&sa)
    });
    for target in internal_reverse {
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
        assert!(stats.nodes_parsed > 1000, "nodes_parsed={}", stats.nodes_parsed);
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
        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap(),
        );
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
        let out = engine.route(&req).expect("Dreieich border-crossing route must succeed");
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
            assert_ne!(actual.selev, i16::MIN, "trackpoint {i} should have DEM elevation");
        }
        assert_eq!(track.distance, 710);
        assert_eq!(track.cost, 710);

        // Alternative route (alternativeidx=1) should also succeed
        let mut alt_req = req.clone();
        alt_req.alternative_idx = 1;
        let alt_out = engine.route(&alt_req).expect("Dreieich alternative route must succeed");
        let alt_track = alt_out.track.unwrap();
        assert!(alt_track.distance >= track.distance);

        // Far-off destination test matching RoutingEngineTest.routeDestinationPointFarOff
        let far_req = RoutingRequest::new(vec![
            WaypointInput::from_lon_lat("from", 8.720897, 50.002515),
            WaypointInput::from_lon_lat("to", 16.723658, 49.997510),
        ]);
        assert!(engine.route(&far_req).is_err(), "far-off destination should fail");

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
        let ov_out = engine_ov.route(&ov_req).expect("overrideParam route must succeed");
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
            assert!(out.track.unwrap().distance > 500, "{prof_name} track distance");
        }

        let _ = fs::remove_dir_all(&out_dir);
    }
}

//! Arena-backed OSM routing graph, `DirectWeaver`, and `NodesCache`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

/// Dense index into `GraphArena::nodes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// Dense index into `GraphArena::links`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkId(pub u32);

/// One node in the routing graph arena (idiomatic replacement for Java's `OsmNode extends OsmLink`).
#[derive(Debug, Clone)]
pub struct OsmNode {
    pub coord: RawCoord,
    pub selev: i16,
    pub hollow: bool,
    pub node_description: Option<Arc<[u8]>>,
    pub restrictions: Vec<TurnRestriction>,
    pub first_link: Option<LinkId>,
    pub visit_id: u32,
}

impl OsmNode {
    pub fn new(coord: RawCoord) -> Self {
        Self {
            coord,
            selev: i16::MIN,
            hollow: false,
            node_description: None,
            restrictions: Vec::new(),
            first_link: None,
            visit_id: 0,
        }
    }

    pub fn new_hollow(coord: RawCoord) -> Self {
        Self {
            coord,
            selev: -12345,
            hollow: true,
            node_description: None,
            restrictions: Vec::new(),
            first_link: None,
            visit_id: 0,
        }
    }

    #[inline]
    pub fn elev_meters(&self) -> f64 {
        f64::from(self.selev) / 4.0
    }
}

/// Shared undirected/bidirectional link connecting `n1` (forward source) to `n2` (forward target).
#[derive(Debug, Clone)]
pub struct OsmLink {
    pub n1: NodeId,
    pub n2: NodeId,
    pub next_n1: Option<LinkId>,
    pub next_n2: Option<LinkId>,
    pub description: Option<Arc<[u8]>>,
    pub geometry: Option<Arc<[u8]>>,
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
        if self.n1 == source {
            self.next_n1
        } else {
            self.next_n2
        }
    }
}

/// Contiguous arena storing all woven OSM nodes and links with O(1) coordinate lookup.
#[derive(Debug, Default)]
pub struct GraphArena {
    nodes: Vec<OsmNode>,
    links: Vec<OsmLink>,
    by_pos: HashMap<u64, NodeId>,
}

impl GraphArena {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.links.clear();
        self.by_pos.clear();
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
    pub fn push_link(
        &mut self,
        source: NodeId,
        target: NodeId,
        is_reverse: bool,
        description: Option<Arc<[u8]>>,
        geometry: Option<Arc<[u8]>>,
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
            description,
            geometry,
        });
        self.nodes[n1.0 as usize].first_link = Some(link_id);
        self.nodes[n2.0 as usize].first_link = Some(link_id);
        link_id
    }

    /// Adds or completes an external link from `source` to `target_coord`, matching `OsmNode.addLink`.
    pub fn add_external_link(
        &mut self,
        source: NodeId,
        target_coord: RawCoord,
        is_reverse: bool,
        description: Option<Arc<[u8]>>,
        geometry: Option<Arc<[u8]>>,
    ) {
        if self.nodes[source.0 as usize].coord == target_coord {
            return; // skip self-ref
        }

        // Check if a link to target_coord already exists on `source`
        let mut existing_link: Option<LinkId> = None;
        let mut cur = self.nodes[source.0 as usize].first_link;
        while let Some(lid) = cur {
            let link = &self.links[lid.0 as usize];
            let t = link.target(source);
            if self.nodes[t.0 as usize].coord == target_coord
                && (is_reverse || (link.description.is_none() && !link.is_reverse(source)))
            {
                existing_link = Some(lid);
                break;
            }
            cur = link.next(source);
        }

        if let Some(lid) = existing_link {
            if !is_reverse {
                let link = &mut self.links[lid.0 as usize];
                link.description = description;
                link.geometry = geometry;
            }
            return;
        }

        let target = self.get_or_create_hollow(target_coord);
        if is_reverse {
            self.push_link(source, target, true, None, None);
        } else {
            self.push_link(source, target, false, description, geometry);
        }
    }

    /// Iterates all `(LinkId, target NodeId, is_reverse)` incident to `source`.
    pub fn links_of(&self, source: NodeId) -> LinkIter<'_> {
        LinkIter {
            arena: self,
            source,
            next: self.nodes[source.0 as usize].first_link,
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
        if node.hollow {
            node.hollow = false;
            node.visit_id = 1;
        }
        node_ids.push(nid);
    }

    let _net_data_size = bc.decode_noisy_number(10);
    let mut geom_writer = ByteWriter::with_capacity(128);
    let mut trans_scratch: Vec<TransferNode> = Vec::new();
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
                arena.node_mut(nid).restrictions.push(tr);
            } else {
                for _ in 0..bit_size {
                    bc.decode_bit();
                }
            }
        }

        selev = selev.wrapping_add(node_ele_diff.decode_signed(&mut bc));
        let node_tags = node_tag_coder.decode_tag_value_set(bc.inner_mut());
        {
            let node = arena.node_mut(nid);
            node.selev = selev as i16;
            node.node_description = node_tags.map(|w| Arc::clone(&w.data));
        }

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
                if matchable {
                    if let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut()) {
                        let use_as_start = match way_validator.as_deref_mut() {
                            Some(v) => v.check_start_way(&wt.data),
                            None => true,
                        };
                        if m.start(ilon, ilat, link_coord.ilon, link_coord.ilat, use_as_start) {
                            active_matcher = true;
                        }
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
                    if active_matcher {
                        if let Some(m) = waypoint_matcher.as_deref_mut() {
                            m.transfer_node(
                                link_coord.ilon - dlon_remaining,
                                link_coord.ilat - dlat_remaining,
                            );
                        }
                    }
                }
                if active_matcher {
                    if let Some(m) = waypoint_matcher.as_deref_mut() {
                        m.end();
                    }
                }
            } else if matchable {
                if let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut()) {
                    let use_as_start = match way_validator.as_deref_mut() {
                        Some(v) => v.check_start_way(&wt.data),
                        None => true,
                    };
                    if m.start(ilon, ilat, link_coord.ilon, link_coord.ilat, use_as_start) {
                        // Match existing forward geometry if already linked
                        if let Some(lid) = arena.node(nid).first_link {
                            let link = arena.link(lid);
                            let t = link.target(nid);
                            if arena.node(t).coord == link_coord {
                                if let Some(geom) = &link.geometry {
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
                        }
                        m.end();
                    }
                }
            }

            if let Some(wt) = way_tags {
                let geometry: Option<Arc<[u8]>> = if !geom_writer.is_empty() {
                    Some(Arc::from(geom_writer.as_slice()))
                } else {
                    None
                };
                let desc = Some(Arc::clone(&wt.data));

                if target_idx != n {
                    let target_nid = node_ids[target_idx];
                    arena.push_link(nid, target_nid, is_reverse, desc, geometry);
                } else {
                    arena.add_external_link(nid, link_coord, is_reverse, desc, geometry);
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
    pub fn reset_graph(&mut self) {
        self.arena.clear();
        self.woven_tiles.clear();
        self.first_file_access_failed = false;
        self.first_file_access_name = None;
    }

    fn ensure_osm_file(&mut self, lon_degree: i32, lat_degree: i32) -> Result<&OsmFile> {
        let key = (lon_degree, lat_degree);
        if !self.osm_files.contains_key(&key) {
            let base = segment_base_name(lon_degree, lat_degree);
            let filename = format!("{base}.rd5");
            let osmf = match self.source.open_osm_file(
                lon_degree,
                lat_degree,
                Some(self.lookup_version),
            )? {
                Some(osmf) => osmf,
                None => Arc::new(OsmFile::empty(lon_degree, lat_degree)),
            };
            if self.first_file_access_name.is_none() {
                self.first_file_access_name = Some(filename);
                self.first_file_access_failed = osmf.filename.is_none();
            }
            self.osm_files.insert(key, osmf);
        }
        Ok(self.osm_files.get(&key).unwrap().as_ref())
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

        let raw_opt = {
            let osmf = self.osm_files.get(&(lon_degree, lat_degree)).unwrap();
            osmf.read_raw_sub_tile(sub_idx)?
        };
        let Some(raw) = raw_opt else {
            self.woven_tiles.insert(tile_key);
            return Ok(true);
        };

        let payload = {
            let osmf = self.osm_files.get(&(lon_degree, lat_degree)).unwrap();
            osmf.verify_sub_tile_crc(&raw)?.to_vec()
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
        if !self.arena.node(node_id).hollow {
            return Ok(true);
        }
        let c = self.arena.node(node_id).coord;
        self.load_tile_for(c.ilon, c.ilat, way_eval, None, false)?;
        Ok(!self.arena.node(node_id).hollow)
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
            .any(|(_, _, t, _)| self.arena.node(t).hollow)
        {
            return Ok(());
        }
        let targets: Vec<NodeId> = self
            .arena
            .links_of(node_id)
            .filter_map(|(_, _, t, _)| self.arena.node(t).hollow.then_some(t))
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

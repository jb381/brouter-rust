//! Decoded, profile-independent form of one MicroCache2 tile.
//!
//! Undoing the statistical bit coding is the expensive part of loading a tile and does not
//! depend on the routing profile. [`DecodedTile`] keeps the result as a plain byte stream that
//! is quick to read, so it can be shared between searches and requests.
//! [`DecodedTile::replay`] applies the profile (tag filtering, access checks, waypoint matching)
//! each time the tile is loaded into a graph.

use std::sync::Arc;

use brouter_util::{BitWriter, ByteReader, ByteWriter, RawCoord};

use crate::WaypointMatcher;
use crate::error::{CodecError, Result};
use crate::micro_cache::{MicroCacheVisitor, decode_micro_cache, expand_morton};
use crate::tag_value::{AccessType, TagValueValidator, TagValueWrapper, UsableTags};

// Codes starting a node in `DecodedTile::body`; larger ones are `NODE_TAGS + tag index`.
const NODE_EMPTY: u32 = 0;
const NODE_UNTAGGED: u32 = 1;
const NODE_TAGS: u32 = 2;
/// Ends a node's links. Other link codes are `1 + 2 * tag index + is_reverse`.
const LINKS_END: u32 = 0;

/// Turn restriction stored at a tile node.
#[derive(Debug, Clone, Copy)]
pub struct TileRestriction {
    pub node_idx: usize,
    pub exceptions: i16,
    pub is_positive: bool,
    pub from: RawCoord,
    pub to: RawCoord,
}

/// One link that is usable with the current profile.
#[derive(Debug)]
pub struct TileLink<'a> {
    pub node_idx: usize,
    /// Equals `node_idx` if the link leaves the tile.
    pub target_idx: usize,
    pub target: RawCoord,
    pub is_reverse: bool,
    /// Position of `tags` in the tile's way tag table, below [`DecodedTile::way_tag_count`].
    pub tag_idx: usize,
    pub tags: &'a [u8],
    /// Transfer nodes as `(dlon, dlat, elevation difference)` varint triples.
    pub geometry: &'a [u8],
}

/// Receives a tile's content from [`DecodedTile::replay`] in the order of the encoded stream.
pub trait TileVisitor {
    fn on_nodes(&mut self, tile: &DecodedTile, coords: &[RawCoord]);
    fn on_restriction(&mut self, _restriction: &TileRestriction) {}
    /// `tags` is `(position in the tile's node tag table, encoded tags)`.
    fn on_node(&mut self, _node_idx: usize, _selev: i16, _tags: Option<(usize, &[u8])>) {}
    /// Called before [`Self::on_link`] for reverse links the matcher should see. Their geometry
    /// is stored with the forward link, so the visitor has to look it up.
    fn on_reverse_match(
        &mut self,
        link: &TileLink<'_>,
        use_as_start: bool,
        matcher: &mut dyn WaypointMatcher,
    );
    fn on_link(&mut self, _link: &TileLink<'_>) {}
}

/// See the [module documentation](self).
#[derive(Debug)]
pub struct DecodedTile {
    lon_base: i32,
    lat_base: i32,
    /// Morton-coded node positions relative to the base.
    node_ids: Box<[u32]>,
    /// Nodes with their links, as varints.
    body: Box<[u8]>,
    restrictions: Box<[TileRestriction]>,
    /// Contiguous node tag payloads indexed by `node_tag_offsets`.
    node_tag_bytes: Box<[u8]>,
    /// Prefix offsets into `node_tag_bytes` (`len == node_tag_count + 1`).
    node_tag_offsets: Box<[u32]>,
    /// Unfiltered way tag sets as varints: `{lookup index delta, value}, 0`.
    way_tags: Box<[u8]>,
    way_tag_count: u32,
}

impl DecodedTile {
    /// Decodes a complete tile without applying any profile.
    pub fn decode(encoded: &[u8], lon_idx: i32, lat_idx: i32, divisor: i32) -> Result<Self> {
        let mut dictionary = WayTagRecorder::default();
        let mut tile = TileRecorder::default();
        decode_micro_cache(
            encoded,
            lon_idx,
            lat_idx,
            divisor,
            Some(&mut dictionary),
            None,
            &mut tile,
        )?;

        let total_node_tag_bytes: usize = tile.node_tags.iter().map(|t| t.len()).sum();
        let mut node_tag_bytes = Vec::with_capacity(total_node_tag_bytes);
        let mut node_tag_offsets = Vec::with_capacity(tile.node_tags.len() + 1);
        node_tag_offsets.push(0);
        for tags in &tile.node_tags {
            node_tag_bytes.extend_from_slice(tags);
            let end = u32::try_from(node_tag_bytes.len()).map_err(|_| {
                CodecError::CorruptData("node tag slab exceeds u32 capacity".into())
            })?;
            node_tag_offsets.push(end);
        }

        let cell_size = 1_000_000 / divisor;
        Ok(Self {
            lon_base: lon_idx.wrapping_mul(cell_size),
            lat_base: lat_idx.wrapping_mul(cell_size),
            node_ids: tile.node_ids.into(),
            body: tile.body.into_vec().into(),
            restrictions: tile.restrictions.into(),
            node_tag_bytes: node_tag_bytes.into(),
            node_tag_offsets: node_tag_offsets.into(),
            way_tags: dictionary.sets.into_vec().into(),
            way_tag_count: dictionary.count,
        })
    }

    #[inline]
    pub fn node_count(&self) -> usize {
        self.node_ids.len()
    }

    /// Returns the tile's base coordinate `(lon_base, lat_base)` used for Morton expansion.
    #[inline]
    pub fn base_coords(&self) -> (i32, i32) {
        (self.lon_base, self.lat_base)
    }

    /// Returns the tile's sorted Morton-coded node IDs.
    #[inline]
    pub fn morton_ids(&self) -> &[u32] {
        &self.node_ids
    }

    #[inline]
    pub fn node_tag_count(&self) -> usize {
        self.node_tag_offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn way_tag_count(&self) -> usize {
        self.way_tag_count as usize
    }

    /// Approximate memory held by this tile.
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.node_ids)
            + self.body.len()
            + size_of_val(&*self.restrictions)
            + self.node_tag_bytes.len()
            + size_of_val(&*self.node_tag_offsets)
            + self.way_tags.len()
    }

    fn filter_way_tags(
        &self,
        validator: &mut dyn TagValueValidator,
    ) -> Result<Vec<Option<UsableTags>>> {
        let mut filtered = Vec::with_capacity(self.way_tag_count());
        let mut scratch = BitWriter::with_capacity(32);
        let mut tags = Vec::with_capacity(64);
        let mut sets = ByteReader::new(&self.way_tags);
        while sets.has_more_data() {
            tags.clear();
            let mut idx = 0;
            loop {
                let delta = sets.read_var_u32()?;
                if delta == 0 {
                    break;
                }
                idx += delta;
                tags.push((idx, sets.read_var_u32()?));
            }
            filtered.push(validator.filter(&tags, &mut scratch));
        }
        Ok(filtered)
    }

    /// Feeds the tile to `visitor`, leaving out links `validator` forbids, and reports matchable
    /// ways to `matcher`.
    pub fn replay<V: TileVisitor>(
        &self,
        validator: &mut dyn TagValueValidator,
        mut matcher: Option<&mut dyn WaypointMatcher>,
        visitor: &mut V,
    ) -> Result<()> {
        let way_tags = self.filter_way_tags(validator)?;
        let coords: Vec<RawCoord> = self
            .node_ids
            .iter()
            .map(|&id| expand_morton(self.lon_base, self.lat_base, id))
            .collect();
        visitor.on_nodes(self, &coords);

        let mut body = ByteReader::new(&self.body);
        let mut restrictions = self.restrictions.iter().peekable();
        let mut selev = 0i16;
        for (node_idx, &source) in coords.iter().enumerate() {
            let node_code = body.read_var_u32()?;
            if node_code == NODE_EMPTY {
                continue;
            }
            selev = selev.wrapping_add(body.read_var_i32()? as i16);
            while let Some(r) = restrictions.next_if(|r| r.node_idx == node_idx) {
                visitor.on_restriction(r);
            }
            let node_tags = (node_code >= NODE_TAGS).then(|| {
                let tag_idx = (node_code - NODE_TAGS) as usize;
                let start = self.node_tag_offsets[tag_idx] as usize;
                let end = self.node_tag_offsets[tag_idx + 1] as usize;
                (tag_idx, &self.node_tag_bytes[start..end])
            });
            visitor.on_node(node_idx, selev, node_tags);

            loop {
                let link_code = body.read_var_u32()?;
                if link_code == LINKS_END {
                    break;
                }
                let target_idx = node_idx.wrapping_add_signed(body.read_var_i32()? as isize);
                let target = if target_idx == node_idx {
                    let dlon = body.read_var_i32()?;
                    let dlat = body.read_var_i32()?;
                    RawCoord::new(source.ilon.wrapping_add(dlon), source.ilat.wrapping_add(dlat))
                } else {
                    coords[target_idx]
                };
                let geometry_len = body.read_var_u32()? as usize;
                let geometry = body.read_bytes(geometry_len)?;
                let tag_idx = ((link_code - 1) >> 1) as usize;
                let Some((tags, access_type)) = &way_tags[tag_idx] else {
                    continue;
                };
                let link = TileLink {
                    node_idx,
                    target_idx,
                    target,
                    is_reverse: (link_code - 1) & 1 != 0,
                    tag_idx,
                    tags,
                    geometry,
                };
                if *access_type >= AccessType::Normal
                    && let Some(matcher) = matcher.as_deref_mut()
                {
                    let use_as_start = validator.check_start_way(tags);
                    if link.is_reverse {
                        visitor.on_reverse_match(&link, use_as_start, matcher);
                    } else {
                        match_link(source, &link, use_as_start, matcher)?;
                    }
                }
                visitor.on_link(&link);
            }
        }
        Ok(())
    }
}

fn match_link(
    source: RawCoord,
    link: &TileLink<'_>,
    use_as_start: bool,
    matcher: &mut dyn WaypointMatcher,
) -> Result<()> {
    let target = link.target;
    if !matcher.start(source.ilon, source.ilat, target.ilon, target.ilat, use_as_start) {
        return Ok(());
    }
    let (mut ilon, mut ilat) = (source.ilon, source.ilat);
    let mut geometry = ByteReader::new(link.geometry);
    while geometry.has_more_data() {
        ilon = ilon.wrapping_add(geometry.read_var_i32()?);
        ilat = ilat.wrapping_add(geometry.read_var_i32()?);
        geometry.read_var_i32()?;
        matcher.transfer_node(ilon, ilat);
    }
    matcher.end();
    Ok(())
}

/// Collects the unfiltered way tag dictionary while the decoder reads it. As it accepts every
/// set that is not empty, `TagValueWrapper::dictionary_idx` is the position in `sets`.
#[derive(Default)]
struct WayTagRecorder {
    sets: ByteWriter,
    count: u32,
    no_data: Arc<[u8]>,
}

impl TagValueValidator for WayTagRecorder {
    fn filter(
        &mut self,
        tags: &[(u32, u32)],
        _scratch: &mut BitWriter,
    ) -> Option<UsableTags> {
        if tags.is_empty() {
            return None;
        }
        let mut last_idx = 0;
        for &(idx, value) in tags {
            self.sets.write_var_u32(idx - last_idx);
            self.sets.write_var_u32(value);
            last_idx = idx;
        }
        self.sets.write_var_u32(0);
        self.count += 1;
        Some((Arc::clone(&self.no_data), AccessType::Normal))
    }
    fn access_type(&mut self, _: &[u8]) -> AccessType {
        AccessType::Normal
    }
    fn unify(&mut self, tag_value_set: &[u8]) -> Arc<[u8]> {
        tag_value_set.into()
    }
    fn is_lookup_idx_used(&self, _: usize) -> bool {
        true
    }
    fn check_start_way(&mut self, _: &[u8]) -> bool {
        true
    }
}

#[derive(Default)]
struct TileRecorder {
    node_ids: Vec<u32>,
    body: ByteWriter,
    geometry: ByteWriter,
    restrictions: Vec<TileRestriction>,
    node_tags: Vec<Arc<[u8]>>,
    last_selev: i16,
}

impl MicroCacheVisitor for TileRecorder {
    fn on_header(&mut self, faid: &[u32], _coords: &[RawCoord], _net_data_size: usize) {
        self.node_ids = faid.to_vec();
        self.body = ByteWriter::with_capacity(faid.len().min(1 << 16) * 16);
    }

    fn on_empty_node(&mut self, _n: usize) {
        self.body.write_var_u32(NODE_EMPTY);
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
        self.restrictions.push(TileRestriction {
            node_idx: n,
            exceptions,
            is_positive,
            from: RawCoord::new(from_lon, from_lat),
            to: RawCoord::new(to_lon, to_lat),
        });
    }

    fn on_node_meta(&mut self, _n: usize, selev: i16, node_tags: Option<&TagValueWrapper>) {
        let code = match node_tags {
            Some(tags) => {
                let idx = tags.dictionary_idx as usize;
                if idx >= self.node_tags.len() {
                    self.node_tags.resize_with(idx + 1, Arc::default);
                }
                if self.node_tags[idx].is_empty() {
                    self.node_tags[idx] = Arc::clone(&tags.data);
                }
                NODE_TAGS + tags.dictionary_idx
            }
            None => NODE_UNTAGGED,
        };
        self.body.write_var_u32(code);
        self.body
            .write_var_i32(i32::from(selev.wrapping_sub(self.last_selev)));
        self.last_selev = selev;
    }

    fn on_link_start(
        &mut self,
        n: usize,
        target_idx: usize,
        is_reverse: bool,
        dlon: i32,
        dlat: i32,
        way_tags: Option<&TagValueWrapper>,
    ) {
        // Links without tags are unusable with every profile.
        let Some(tags) = way_tags else { return };
        self.body
            .write_var_u32(1 + 2 * tags.dictionary_idx + u32::from(is_reverse));
        self.body.write_var_i32(target_idx as i32 - n as i32);
        if target_idx == n {
            self.body.write_var_i32(dlon);
            self.body.write_var_i32(dlat);
        }
    }

    fn on_transfer_node(
        &mut self,
        dlon: i32,
        dlat: i32,
        ele_diff: i32,
        _way_tags: Option<&TagValueWrapper>,
    ) {
        self.geometry.write_var_i32(dlon);
        self.geometry.write_var_i32(dlat);
        self.geometry.write_var_i32(ele_diff);
    }

    fn on_link_end(
        &mut self,
        _n: usize,
        _target_idx: usize,
        _is_reverse: bool,
        _link_coord: RawCoord,
        way_tags: Option<&TagValueWrapper>,
    ) {
        if way_tags.is_some() {
            self.body.write_var_u32(self.geometry.len() as u32);
            self.body.write_bytes(self.geometry.as_slice());
        }
        self.geometry.clear();
    }

    fn on_node_end(&mut self, _n: usize) {
        self.body.write_var_u32(LINKS_END);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MicroCacheBuilder;
    use brouter_util::BitReader;

    const DIVISOR: i32 = 32;
    const LON_IDX: i32 = 188 * DIVISOR + 3;
    const LAT_IDX: i32 = 140 * DIVISOR + 5;

    fn tags(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut w = BitWriter::new();
        let mut last = 0;
        for &(idx, value) in pairs {
            w.encode_var_bits(idx - last);
            w.encode_var_bits(value);
            last = idx;
        }
        w.encode_var_bits(0);
        w.finish()
    }

    /// Reads lookups 1 to 9, forbids `1=7`, and does not match waypoints to `1=8`.
    #[derive(Default)]
    struct TestProfile {
        calls: Vec<String>,
    }

    impl TagValueValidator for TestProfile {
        fn access_type(&mut self, set: &[u8]) -> AccessType {
            self.calls.push(format!("access {set:?}"));
            let mut r = BitReader::new(set);
            match (r.decode_var_bits(), r.decode_var_bits()) {
                (1, 7) => AccessType::Forbidden,
                (1, 8) => AccessType::NoMatching,
                _ => AccessType::Normal,
            }
        }
        fn unify(&mut self, set: &[u8]) -> Arc<[u8]> {
            self.calls.push(format!("unify {set:?}"));
            set.into()
        }
        fn is_lookup_idx_used(&self, idx: usize) -> bool {
            idx < 10
        }
        fn check_start_way(&mut self, set: &[u8]) -> bool {
            set.len() != 2
        }
    }

    #[derive(Default)]
    struct TestMatcher {
        calls: Vec<String>,
    }

    impl WaypointMatcher for TestMatcher {
        fn state_version(&self) -> u64 {
            0
        }

        fn start(&mut self, a: i32, b: i32, c: i32, d: i32, start: bool) -> bool {
            self.calls.push(format!("start {a} {b} {c} {d} {start}"));
            // Decline every third link.
            !self.calls.len().is_multiple_of(3)
        }
        fn transfer_node(&mut self, lon: i32, lat: i32) {
            self.calls.push(format!("transfer {lon} {lat}"));
        }
        fn end(&mut self) {
            self.calls.push("end".into());
        }
    }

    /// Records the nodes and usable links reported by either decoder in the same form.
    #[derive(Default, Debug, PartialEq)]
    struct Events {
        coords: Vec<RawCoord>,
        log: Vec<String>,
        reverse_matches: usize,
        geometry: Vec<i32>,
    }

    impl MicroCacheVisitor for Events {
        fn on_header(&mut self, _: &[u32], coords: &[RawCoord], _: usize) {
            self.coords = coords.to_vec();
        }
        fn on_restriction(&mut self, n: usize, e: i16, p: bool, a: i32, b: i32, c: i32, d: i32) {
            self.log.push(format!("restriction {n} {e} {p} {a} {b} {c} {d}"));
        }
        fn on_node_meta(&mut self, n: usize, selev: i16, tags: Option<&TagValueWrapper>) {
            self.log
                .push(format!("node {n} {selev} {:?}", tags.map(|t| &t.data)));
        }
        fn on_link_start(
            &mut self,
            _: usize,
            _: usize,
            _: bool,
            _: i32,
            _: i32,
            _: Option<&TagValueWrapper>,
        ) {
            self.geometry.clear();
        }
        fn on_transfer_node(&mut self, a: i32, b: i32, c: i32, _: Option<&TagValueWrapper>) {
            self.geometry.extend([a, b, c]);
        }
        fn on_link_end(
            &mut self,
            n: usize,
            target: usize,
            rev: bool,
            coord: RawCoord,
            tags: Option<&TagValueWrapper>,
        ) {
            if let Some(tags) = tags {
                let (data, geometry) = (&tags.data[..], &self.geometry);
                self.log
                    .push(format!("link {n} {target} {rev} {coord:?} {data:?} {geometry:?}"));
            }
            self.geometry.clear();
        }
    }

    impl TileVisitor for Events {
        fn on_nodes(&mut self, tile: &DecodedTile, coords: &[RawCoord]) {
            assert_eq!(tile.node_count(), coords.len());
            self.coords = coords.to_vec();
        }
        fn on_restriction(&mut self, r: &TileRestriction) {
            let (e, p) = (r.exceptions, r.is_positive);
            MicroCacheVisitor::on_restriction(
                self, r.node_idx, e, p, r.from.ilon, r.from.ilat, r.to.ilon, r.to.ilat,
            );
        }
        fn on_node(&mut self, n: usize, selev: i16, tags: Option<(usize, &[u8])>) {
            self.log
                .push(format!("node {n} {selev} {:?}", tags.map(|(_, data)| data)));
        }
        fn on_reverse_match(&mut self, link: &TileLink<'_>, _: bool, _: &mut dyn WaypointMatcher) {
            assert!(link.is_reverse);
            self.reverse_matches += 1;
        }
        fn on_link(&mut self, link: &TileLink<'_>) {
            let mut geometry = Vec::new();
            let mut r = ByteReader::new(link.geometry);
            while r.has_more_data() {
                geometry.push(r.read_var_i32().unwrap());
            }
            self.log.push(format!(
                "link {} {} {} {:?} {:?} {geometry:?}",
                link.node_idx, link.target_idx, link.is_reverse, link.target, link.tags
            ));
        }
    }

    fn sample_tile() -> Vec<u8> {
        let base = RawCoord::new(LON_IDX * 31_250, LAT_IDX * 31_250);
        let mut tile = MicroCacheBuilder::new(LON_IDX, LAT_IDX, DIVISOR);
        let mut nodes: Vec<RawCoord> = (0..40)
            .map(|i| RawCoord::new(base.ilon + 100 + i * 700, base.ilat + 50 + (i * 7919) % 30_000))
            .collect();
        nodes.sort_by_key(|c| crate::shrink_morton(base.ilon, base.ilat, c.pack_id()));
        // Usable, partly usable, forbidden, not matchable, and entirely unused tag sets.
        let ways = [
            tags(&[(1, 2)]),
            tags(&[(1, 3), (4, 200), (30, 5)]),
            tags(&[(1, 7), (5, 1)]),
            tags(&[(1, 8)]),
            tags(&[(20, 1), (4000, 2)]),
        ];
        for (i, &node) in nodes.iter().enumerate() {
            if i % 13 != 5 {
                let w = tile.writer_mut();
                if i % 7 == 3 {
                    w.write_bool(true);
                    w.write_i16((i % 4) as i16);
                    w.write_bool(i % 2 == 0);
                    for v in [node.ilon - 9, node.ilat + 8, node.ilon + 7, node.ilat - 6] {
                        w.write_i32(v);
                    }
                }
                w.write_bool(false);
                w.write_i16(if i % 11 == 4 { i16::MIN } else { (i as i16 * 37) % 900 });
                let node_tags = tags(&[(2, i as u32 % 3)]);
                w.write_var_bytes((i % 4 == 0).then_some(&node_tags[..]));
                for k in 0..i % 4 {
                    let external = k == 2;
                    let target = if external {
                        RawCoord::new(base.ilon - 5_000 - i as i32, base.ilat + 40_000)
                    } else {
                        nodes[(i + 1 + k * 5) % nodes.len()]
                    };
                    let is_reverse = external && i % 8 == 3;
                    let size = w.write_size_placeholder();
                    w.write_var_i32(target.ilon - node.ilon);
                    w.write_var_i32(target.ilat - node.ilat);
                    w.write_mode_and_desc(is_reverse, Some(&ways[(i + k) % ways.len()]));
                    if !is_reverse {
                        for t in 0..(i as i32 % 3) {
                            w.write_var_i32(300 + t);
                            w.write_var_i32(-20 * t);
                            w.write_var_i32(t - 1);
                        }
                    }
                    w.inject_size(size);
                }
            }
            tile.finish_node(node.pack_id());
        }
        tile.finish().encode().unwrap()
    }

    #[test]
    fn replay_reports_the_same_as_decoding_with_the_profile() {
        let encoded = sample_tile();

        let (mut profile, mut matcher) = (TestProfile::default(), TestMatcher::default());
        let mut expected = Events::default();
        decode_micro_cache(
            &encoded,
            LON_IDX,
            LAT_IDX,
            DIVISOR,
            Some(&mut profile),
            Some(&mut matcher),
            &mut expected,
        )
        .unwrap();
        for kind in ["restriction", "node", "link"] {
            assert!(expected.log.iter().any(|e| e.starts_with(kind)), "{kind}");
        }
        assert!(matcher.calls.iter().any(|c| c.starts_with("transfer")));

        let tile = DecodedTile::decode(&encoded, LON_IDX, LAT_IDX, DIVISOR).unwrap();
        // A second replay must not depend on the first.
        for _ in 0..2 {
            let (mut p, mut m) = (TestProfile::default(), TestMatcher::default());
            let mut actual = Events::default();
            tile.replay(&mut p, Some(&mut m), &mut actual).unwrap();
            assert!(actual.reverse_matches > 0);
            actual.reverse_matches = 0;
            assert_eq!(actual, expected);
            assert_eq!(p.calls, profile.calls);
            assert_eq!(m.calls, matcher.calls);
        }
    }

    #[test]
    fn truncated_tile_is_an_error() {
        let encoded = sample_tile();
        for len in [0, 1, encoded.len() / 3, encoded.len() / 2] {
            assert!(DecodedTile::decode(&encoded[..len], LON_IDX, LAT_IDX, DIVISOR).is_err());
        }
    }
}

//! MicroCache & MicroCache2 statistical tile decoder/encoder matching
//! `btools.codec.MicroCache` and `btools.codec.MicroCache2`.

use std::collections::{HashMap, VecDeque};

use brouter_util::{ByteReader, ByteWriter, FastBuildHasher, RawCoord};

use crate::error::{CodecError, Result};
use crate::noisy_diff::{NoisyDiffDecoder, NoisyDiffEncoder};
use crate::stat_coder::{StatBitReader, StatBitWriter};
use crate::tag_value::{
    AccessType, TagValueDecoder, TagValueEncoder, TagValueValidator, TagValueWrapper,
};
use crate::WaypointMatcher;

/// Compacts 15 bits from even bit positions `0, 2, ..., 28` into bits `0..=14`.
#[inline]
fn compact_even_15(mut x: u32) -> u32 {
    x = (x | (x >> 1)) & 0x3333_3333;
    x = (x | (x >> 2)) & 0x0f0f_0f0f;
    x = (x | (x >> 4)) & 0x00ff_00ff;
    x = (x | (x >> 8)) & 0x0000_ffff;
    x
}

/// Expands a 30-bit Morton-interleaved micro-cache ID into a `RawCoord`.
#[inline]
pub fn expand_morton(lon_base: i32, lat_base: i32, id32: u32) -> RawCoord {
    let dlon = compact_even_15(id32 & 0x1555_5555);
    let dlat = compact_even_15((id32 >> 1) & 0x1555_5555);
    RawCoord::new(lon_base + dlon as i32, lat_base + dlat as i32)
}

/// Spreads the low 15 bits across even bit positions `0, 2, ..., 28`.
#[inline]
fn part1by1_15(mut x: u32) -> u32 {
    x &= 0x0000_7fff;
    x = (x | (x << 8)) & 0x00ff_00ff;
    x = (x | (x << 4)) & 0x0f0f_0f0f;
    x = (x | (x << 2)) & 0x3333_3333;
    x = (x | (x << 1)) & 0x5555_5555;
    x
}

#[inline]
fn shrink_morton_delta(dlon: u32, dlat: u32) -> u32 {
    part1by1_15(dlon) | (part1by1_15(dlat) << 1)
}

/// Shrinks a 64-bit packed `RawCoord` ID into a 30-bit Morton-interleaved ID.
#[inline]
pub fn shrink_morton(lon_base: i32, lat_base: i32, id64: u64) -> u32 {
    let c = RawCoord::from_packed_id(id64);
    let dlon = (c.ilon - lon_base) as u32;
    let dlat = (c.ilat - lat_base) as u32;
    shrink_morton_delta(dlon, dlat)
}

/// Most nodes a tile may have, each of which takes up to 30 bytes to decode. In Central Europe,
/// the largest tile has 22,000.
const MAX_NODES: usize = 1 << 20;
/// Every node takes at least this many bits: features, height and number of links.
const MIN_NODE_BITS: usize = 4;
/// Worst-case bits consumed by one transfer node: two `decode_predicted_value` calls
/// (`nb <= 30`, since `i32::MIN.unsigned_abs() / 3 < 2^30`) plus one `trans_ele_diff`
/// (`noisy_bits <= 24`, enforced in `NoisyDiffDecoder::from_reader`). Each `decode_var_bits`
/// consumes at most 61 bits (capped at 31 leading zeros in `decode_var_bits_large`), plus
/// 1 sign bit: `2 * (30 + 62) + (24 + 62) = 270`.
const MAX_TRANSFER_NODE_BITS: usize = 2 * (30 + 61 + 1) + (24 + 61 + 1);

/// Zero-overhead visitor callbacks for [`decode_micro_cache`].
pub trait MicroCacheVisitor {
    fn on_header(&mut self, faid: &[u32], coords: &[RawCoord], net_data_size: usize);
    fn on_empty_node(&mut self, _n: usize) {}
    #[allow(clippy::too_many_arguments)]
    fn on_restriction(
        &mut self,
        n: usize,
        exceptions: i16,
        is_positive: bool,
        from_lon: i32,
        from_lat: i32,
        to_lon: i32,
        to_lat: i32,
    );
    fn on_node_meta(&mut self, n: usize, selev: i16, node_tags: Option<&TagValueWrapper>);
    fn on_link_start(
        &mut self,
        n: usize,
        target_idx: usize,
        is_reverse: bool,
        dlon: i32,
        dlat: i32,
        way_tags: Option<&TagValueWrapper>,
    );
    fn on_transfer_node(
        &mut self,
        dlon: i32,
        dlat: i32,
        ele_diff: i32,
        way_tags: Option<&TagValueWrapper>,
    );
    fn on_link_end(
        &mut self,
        n: usize,
        target_idx: usize,
        is_reverse: bool,
        link_coord: RawCoord,
        way_tags: Option<&TagValueWrapper>,
    );
    fn on_node_end(&mut self, _n: usize) {}
}

/// Decodes a statistically compressed `.rd5` MicroCache2 block, streaming events into `visitor`.
pub fn decode_micro_cache<V: MicroCacheVisitor>(
    encoded: &[u8],
    lon_idx: i32,
    lat_idx: i32,
    divisor: i32,
    way_validator: Option<&mut dyn TagValueValidator>,
    waypoint_matcher: Option<&mut dyn WaypointMatcher>,
    visitor: &mut V,
) -> Result<usize> {
    let (size, _, _) = decode_micro_cache_inner(
        encoded,
        lon_idx,
        lat_idx,
        divisor,
        way_validator,
        waypoint_matcher,
        visitor,
    )?;
    Ok(size)
}

fn decode_micro_cache_inner<V: MicroCacheVisitor>(
    encoded: &[u8],
    lon_idx: i32,
    lat_idx: i32,
    divisor: i32,
    mut way_validator: Option<&mut dyn TagValueValidator>,
    mut waypoint_matcher: Option<&mut dyn WaypointMatcher>,
    visitor: &mut V,
) -> Result<(usize, Vec<u32>, Vec<RawCoord>)> {
    if encoded.is_empty() {
        return Err(CodecError::CorruptData("empty encoded micro-cache block".into()));
    }
    if divisor <= 0 {
        return Err(CodecError::CorruptData(format!(
            "invalid micro-cache divisor: {divisor}"
        )));
    }
    let max_bits = encoded.len().saturating_mul(8);
    let cell_size = 1_000_000 / divisor;
    let lon_base = lon_idx.wrapping_mul(cell_size);
    let lat_base = lat_idx.wrapping_mul(cell_size);

    let mut bc = StatBitReader::new(encoded);
    let way_tag_coder = TagValueDecoder::try_from_reader(
        bc.inner_mut(),
        way_validator.as_deref_mut().map(|v| v as &mut dyn TagValueValidator),
    )?;
    let node_tag_coder = TagValueDecoder::try_from_reader(bc.inner_mut(), None)?;
    let node_idx_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let node_ele_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let ext_lon_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let ext_lat_diff = NoisyDiffDecoder::from_reader(&mut bc)?;
    let trans_ele_diff = NoisyDiffDecoder::from_reader(&mut bc)?;

    let size = bc.decode_noisy_number(5) as usize;
    if bc.bit_position() > max_bits || size > MAX_NODES.min(max_bits / MIN_NODE_BITS) {
        return Err(CodecError::CorruptData(format!(
            "truncated micro-cache header (size={size}, max_bits={max_bits})"
        )));
    }
    let mut faid = vec![0u32; size];
    bc.decode_sorted_array(&mut faid, 29);

    let coords: Vec<RawCoord> = faid
        .iter()
        .map(|&id32| expand_morton(lon_base, lat_base, id32))
        .collect();
    let net_data_size = bc.decode_noisy_number(10) as usize;
    if bc.bit_position() > max_bits {
        return Err(CodecError::CorruptData(
            "truncated micro-cache node list".into(),
        ));
    }
    visitor.on_header(&faid, &coords, net_data_size);

    let mut selev: i32 = 0;
    for (n, &coord) in coords.iter().enumerate() {
        if bc.bit_position() > max_bits {
            return Err(CodecError::CorruptData(
                "truncated micro-cache bit stream".into(),
            ));
        }
        let (ilon, ilat) = (coord.ilon, coord.ilat);
        let mut tr_exceptions: i16 = 0;
        let mut feature_id = bc.decode_var_bits();
        if feature_id == 13 {
            visitor.on_empty_node(n);
            continue;
        }
        while feature_id != 0 {
            if bc.bit_position() > max_bits {
                return Err(CodecError::CorruptData(
                    "truncated micro-cache bit stream".into(),
                ));
            }
            let bit_size = bc.decode_noisy_number(5);
            if feature_id == 2 {
                tr_exceptions = bc.decode_bounded(1023) as i16;
            } else if feature_id == 1 {
                visitor.on_restriction(
                    n,
                    tr_exceptions,
                    bc.decode_bit(),
                    ilon.wrapping_add(bc.decode_noisy_diff(10)),
                    ilat.wrapping_add(bc.decode_noisy_diff(10)),
                    ilon.wrapping_add(bc.decode_noisy_diff(10)),
                    ilat.wrapping_add(bc.decode_noisy_diff(10)),
                );
                tr_exceptions = 0;
            } else {
                let remaining_bits = max_bits.saturating_sub(bc.bit_position());
                if (bit_size as usize) > remaining_bits {
                    return Err(CodecError::CorruptData(
                        "feature bit_size exceeds remaining micro-cache bits".into(),
                    ));
                }
                for _ in 0..bit_size {
                    bc.decode_bit();
                }
            }
            feature_id = bc.decode_var_bits();
        }

        selev = selev.wrapping_add(node_ele_diff.decode_signed(&mut bc));
        let node_tags = node_tag_coder.decode_tag_value_set(bc.inner_mut());
        visitor.on_node_meta(n, selev as i16, node_tags);

        if bc.bit_position() > max_bits {
            return Err(CodecError::CorruptData(
                "truncated micro-cache bit stream".into(),
            ));
        }
        let links = bc.decode_noisy_number(1);
        let remaining_bits = max_bits.saturating_sub(bc.bit_position());
        if (links as usize) > remaining_bits {
            return Err(CodecError::CorruptData(format!(
                "link count ({links}) exceeds remaining bits ({remaining_bits})"
            )));
        }
        for _ in 0..links {
            if bc.bit_position() > max_bits {
                return Err(CodecError::CorruptData(
                    "truncated micro-cache bit stream".into(),
                ));
            }
            let diff = node_idx_diff.decode_signed(&mut bc);
            let target_signed = n as i64 + i64::from(diff);
            if target_signed < 0 || target_signed >= size as i64 {
                return Err(CodecError::CorruptData(format!(
                    "internal node index out of range: {target_signed} (size {size})"
                )));
            }
            let target_idx = target_signed as usize;

            let (is_reverse, mut dlon_rem, mut dlat_rem) = if target_idx != n {
                (
                    false,
                    coords[target_idx].ilon.wrapping_sub(ilon),
                    coords[target_idx].ilat.wrapping_sub(ilat),
                )
            } else {
                (
                    bc.decode_bit(),
                    ext_lon_diff.decode_signed(&mut bc),
                    ext_lat_diff.decode_signed(&mut bc),
                )
            };

            let way_tags = way_tag_coder.decode_tag_value_set(bc.inner_mut());
            let link_coord = RawCoord::new(ilon.wrapping_add(dlon_rem), ilat.wrapping_add(dlat_rem));
            visitor.on_link_start(n, target_idx, is_reverse, dlon_rem, dlat_rem, way_tags);

            let matchable = way_tags.is_some_and(|w| w.access_type >= AccessType::Normal);
            if !is_reverse {
                let mut active_matcher = false;
                if matchable
                    && let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut())
                {
                    let use_as_start = way_validator
                        .as_deref_mut()
                        .is_none_or(|v| v.check_start_way(&wt.data));
                    active_matcher =
                        m.start(ilon, ilat, link_coord.ilon, link_coord.ilat, use_as_start);
                }

                let trans_count_u32 = bc.decode_var_bits();
                if trans_count_u32 == u32::MAX {
                    return Err(CodecError::CorruptData(
                        "invalid transfer node count".into(),
                    ));
                }
                let trans_count = trans_count_u32 as usize;
                // Each transfer node consumes at least 3 bits (two predicted coords + ele_diff).
                let remaining_bits = max_bits.saturating_sub(bc.bit_position());
                if trans_count > remaining_bits / 3 {
                    return Err(CodecError::CorruptData(format!(
                        "transfer node count ({trans_count}) exceeds remaining bits ({remaining_bits})"
                    )));
                }
                let mut count = i32::try_from(trans_count_u32 + 1).map_err(|_| {
                    CodecError::CorruptData("transfer node count exceeds i32 range".into())
                })?;
                // Skip per-node bounds checks when enough bits remain for the worst case.
                let fast_transfer =
                    remaining_bits >= trans_count.saturating_mul(MAX_TRANSFER_NODE_BITS);
                for _ in 0..trans_count {
                    let dlon = bc.decode_predicted_value(dlon_rem / count);
                    let dlat = bc.decode_predicted_value(dlat_rem / count);
                    dlon_rem = dlon_rem.wrapping_sub(dlon);
                    dlat_rem = dlat_rem.wrapping_sub(dlat);
                    count -= 1;
                    let ele_diff = trans_ele_diff.decode_signed(&mut bc);
                    if !fast_transfer && bc.bit_position() > max_bits {
                        return Err(CodecError::CorruptData(
                            "truncated micro-cache bit stream".into(),
                        ));
                    }
                    visitor.on_transfer_node(dlon, dlat, ele_diff, way_tags);
                    if active_matcher
                        && let Some(m) = waypoint_matcher.as_deref_mut()
                    {
                        m.transfer_node(
                            link_coord.ilon.wrapping_sub(dlon_rem),
                            link_coord.ilat.wrapping_sub(dlat_rem),
                        );
                    }
                }
                if bc.bit_position() > max_bits {
                    return Err(CodecError::CorruptData(
                        "truncated micro-cache bit stream".into(),
                    ));
                }
                if active_matcher
                    && let Some(m) = waypoint_matcher.as_deref_mut()
                {
                    m.end();
                }
            }

            visitor.on_link_end(n, target_idx, is_reverse, link_coord, way_tags);
        }
        visitor.on_node_end(n);
    }
    if bc.bit_position() > max_bits {
        return Err(CodecError::CorruptData(
            "truncated micro-cache bit stream".into(),
        ));
    }
    Ok((size, faid, coords))
}

/// In-memory compact tile cache for a 1/32° (or legacy 1/80°) cell of OSM nodes.
///
/// Mirrors the exact internal wire format of `btools.codec.MicroCache2` so nodes
/// can be decoded from `.rd5`, delta-diffed (`calc_delta` / `add_delta`), and
/// re-encoded back to `.rd5`.
#[derive(Debug, Clone)]
pub struct MicroCache {
    lon_base: i32,
    lat_base: i32,
    cell_size: i32,
    faid: Vec<u32>,
    fapos: Vec<u32>,
    data: Vec<u8>,
}

const REV_NONE: u32 = u32::MAX;

/// `base + offset`, as long as that is a coordinate.
fn add_offset(base: i32, offset: i32) -> Result<i32> {
    base.checked_add(offset)
        .ok_or_else(|| CodecError::CorruptData("coordinate out of range".into()))
}

/// `value - base`, as long as that is a coordinate offset.
fn offset_from(base: i32, value: i32) -> Result<i32> {
    value
        .checked_sub(base)
        .ok_or_else(|| CodecError::CorruptData("coordinate out of range".into()))
}

#[derive(Default)]
struct CacheDecodeVisitor {
    has_validator: bool,
    fapos: Vec<u32>,
    writer: ByteWriter,
    valid_bits: Vec<bool>,
    /// Flat intrusive LIFO list heads per target node (`REV_NONE` = empty).
    rev_head: Vec<u32>,
    /// `(src_node_idx, next_edge_idx)` entries for the intrusive LIFO list.
    rev_edges: Vec<(u32, u32)>,
    rev_overflow: bool,
    size_offset: usize,
    link_valid: bool,
}

struct ValidateVisitor;

impl MicroCacheVisitor for ValidateVisitor {
    fn on_header(&mut self, _: &[u32], _: &[RawCoord], _: usize) {}
    fn on_restriction(&mut self, _: usize, _: i16, _: bool, _: i32, _: i32, _: i32, _: i32) {}
    fn on_node_meta(&mut self, _: usize, _: i16, _: Option<&TagValueWrapper>) {}
    fn on_link_start(&mut self, _: usize, _: usize, _: bool, _: i32, _: i32, _: Option<&TagValueWrapper>) {}
    fn on_transfer_node(&mut self, _: i32, _: i32, _: i32, _: Option<&TagValueWrapper>) {}
    fn on_link_end(&mut self, _: usize, _: usize, _: bool, _: RawCoord, _: Option<&TagValueWrapper>) {}
}

impl MicroCacheVisitor for CacheDecodeVisitor {
    fn on_header(&mut self, faid: &[u32], _coords: &[RawCoord], net_data_size: usize) {
        let n = faid.len();
        self.fapos = vec![0; n];
        // The size comes from the file. Do not reserve gigabytes because a damaged one says so.
        self.writer = ByteWriter::with_capacity(net_data_size.min(1 << 20));
        self.valid_bits = vec![false; n];
        self.rev_head = vec![REV_NONE; n];
        self.rev_edges = Vec::with_capacity(n);
    }

    fn on_empty_node(&mut self, n: usize) {
        self.fapos[n] = self.writer.len() as u32;
        self.valid_bits[n] = true;
    }

    fn on_restriction(
        &mut self,
        _n: usize,
        exceptions: i16,
        is_positive: bool,
        from_lon: i32,
        from_lat: i32,
        to_lon: i32,
        to_lat: i32,
    ) {
        self.writer.write_bool(true);
        self.writer.write_i16(exceptions);
        self.writer.write_bool(is_positive);
        self.writer.write_i32(from_lon);
        self.writer.write_i32(from_lat);
        self.writer.write_i32(to_lon);
        self.writer.write_i32(to_lat);
    }

    fn on_node_meta(&mut self, _n: usize, selev: i16, node_tags: Option<&TagValueWrapper>) {
        self.writer.write_bool(false);
        self.writer.write_i16(selev);
        self.writer
            .write_var_bytes(node_tags.map(|w| w.data.as_ref()));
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
        self.link_valid = way_tags.is_some() || !self.has_validator;
        if self.link_valid {
            self.size_offset = self.writer.write_size_placeholder();
            self.writer.write_var_i32(dlon);
            self.writer.write_var_i32(dlat);
            self.valid_bits[n] = true;
            if target_idx != n {
                let edge_idx = self.rev_edges.len();
                if edge_idx < REV_NONE as usize {
                    let prev = self.rev_head[target_idx];
                    self.rev_head[target_idx] = edge_idx as u32;
                    self.rev_edges.push((n as u32, prev));
                    self.valid_bits[target_idx] = true;
                } else {
                    self.rev_overflow = true;
                }
            }
            self.writer
                .write_mode_and_desc(is_reverse, way_tags.map(|w| w.data.as_ref()));
        }
    }

    fn on_transfer_node(
        &mut self,
        dlon: i32,
        dlat: i32,
        ele_diff: i32,
        _way_tags: Option<&TagValueWrapper>,
    ) {
        if self.link_valid {
            self.writer.write_var_i32(dlon);
            self.writer.write_var_i32(dlat);
            self.writer.write_var_i32(ele_diff);
        }
    }

    fn on_link_end(
        &mut self,
        _n: usize,
        _target_idx: usize,
        _is_reverse: bool,
        _link_coord: RawCoord,
        _way_tags: Option<&TagValueWrapper>,
    ) {
        if self.link_valid {
            self.writer.inject_size(self.size_offset);
        }
    }

    fn on_node_end(&mut self, n: usize) {
        self.fapos[n] = self.writer.len() as u32;
    }
}

impl MicroCache {
    /// Validates the compressed bit stream without assembling a graph or node payloads.
    pub fn validate_encoded(encoded: &[u8], lon_idx: i32, lat_idx: i32, divisor: i32) -> Result<()> {
        decode_micro_cache(encoded, lon_idx, lat_idx, divisor, None, None, &mut ValidateVisitor)?;
        Ok(())
    }

    /// Creates an empty micro-cache (used for cells with no OSM data).
    pub fn empty(lon_idx: i32, lat_idx: i32, divisor: i32) -> Self {
        let divisor = divisor.max(1);
        let cell_size = 1_000_000 / divisor;
        Self {
            lon_base: lon_idx.wrapping_mul(cell_size),
            lat_base: lat_idx.wrapping_mul(cell_size),
            cell_size,
            faid: Vec::new(),
            fapos: Vec::new(),
            data: Vec::new(),
        }
    }

    fn empty_non_virgin() -> Self {
        Self {
            lon_base: 0,
            lat_base: 0,
            cell_size: 0,
            faid: Vec::new(),
            fapos: Vec::new(),
            data: Vec::new(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.faid.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.faid.is_empty()
    }

    #[inline]
    fn expand_id(&self, id32: u32) -> u64 {
        expand_morton(self.lon_base, self.lat_base, id32).pack_id()
    }

    #[inline]
    fn shrink_id(&self, id64: u64) -> u32 {
        shrink_morton(self.lon_base, self.lat_base, id64)
    }

    #[inline]
    pub fn id_for_index(&self, i: usize) -> u64 {
        self.expand_id(self.faid[i])
    }

    #[inline]
    fn start_pos(&self, n: usize) -> usize {
        if n > 0 { self.fapos[n - 1] as usize } else { 0 }
    }

    /// Returns the raw byte slice for node index `n`.
    #[inline]
    pub fn node_slice(&self, n: usize) -> &[u8] {
        &self.data[self.start_pos(n)..self.fapos[n] as usize]
    }

    /// Looks up `id64` by binary search and returns its serialized node body.
    pub fn get_node(&self, id64: u64) -> Option<&[u8]> {
        let c = RawCoord::from_packed_id(id64);
        if self.faid.is_empty()
            || c.ilon < self.lon_base
            || c.ilon >= self.lon_base + self.cell_size
            || c.ilat < self.lat_base
            || c.ilat >= self.lat_base + self.cell_size
        {
            return None;
        }
        let idx = self.faid.binary_search(&self.shrink_id(id64)).ok()?;
        Some(self.node_slice(idx))
    }

    /// Decodes a statistically compressed `.rd5` MicroCache2 block.
    pub fn decode(
        encoded: &[u8],
        lon_idx: i32,
        lat_idx: i32,
        divisor: i32,
        way_validator: Option<&mut dyn TagValueValidator>,
        waypoint_matcher: Option<&mut dyn WaypointMatcher>,
    ) -> Result<Self> {
        if divisor <= 0 {
            return Err(CodecError::CorruptData(format!(
                "invalid micro-cache divisor: {divisor}"
            )));
        }
        let cell_size = 1_000_000 / divisor;
        let lon_base = lon_idx.wrapping_mul(cell_size);
        let lat_base = lat_idx.wrapping_mul(cell_size);
        let mut visitor = CacheDecodeVisitor {
            has_validator: way_validator.is_some(),
            ..Default::default()
        };
        let (size, mut faid, coords) = decode_micro_cache_inner(
            encoded,
            lon_idx,
            lat_idx,
            divisor,
            way_validator,
            waypoint_matcher,
            &mut visitor,
        )?;
        if visitor.rev_overflow {
            return Err(CodecError::CorruptData(
                "micro-cache reverse edge count exceeds u32 capacity".into(),
            ));
        }

        // Rebuild final contiguous buffer with synthesized internal reverse links appended
        // matching MicroCache2's LIFO LinkedListContainer order.
        let old_data = visitor.writer.into_vec();
        let mut final_data =
            ByteWriter::with_capacity(old_data.len() + visitor.rev_edges.len().saturating_mul(12));

        let mut start_pos = 0usize;
        let mut write_idx = 0usize;
        for n in 0..size {
            let end_pos = visitor.fapos[n] as usize;
            if visitor.valid_bits[n] {
                final_data.write_bytes(&old_data[start_pos..end_pos]);
                let mut edge = visitor.rev_head[n];
                while edge != REV_NONE {
                    let (src_idx, next) = visitor.rev_edges[edge as usize];
                    let src = src_idx as usize;
                    let size_offset = final_data.write_size_placeholder();
                    final_data.write_var_i32(coords[src].ilon - coords[n].ilon);
                    final_data.write_var_i32(coords[src].ilat - coords[n].ilat);
                    final_data.write_mode_and_desc(true, None);
                    final_data.inject_size(size_offset);
                    edge = next;
                }
                if write_idx != n {
                    faid[write_idx] = faid[n];
                }
                visitor.fapos[write_idx] = final_data.len() as u32;
                write_idx += 1;
            }
            start_pos = end_pos;
        }
        faid.truncate(write_idx);
        visitor.fapos.truncate(write_idx);

        Ok(Self {
            lon_base,
            lat_base,
            cell_size,
            faid,
            fapos: visitor.fapos,
            data: final_data.into_vec(),
        })
    }

    /// Statistically encodes this micro-cache into the `.rd5` MicroCache2 wire format.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let size = self.faid.len();
        let mut id_map: HashMap<u32, usize, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(size, FastBuildHasher);
        for (n, &id32) in self.faid.iter().enumerate() {
            id_map.insert(id32, n);
        }

        let mut link_counts: VecDeque<u32> = VecDeque::with_capacity(size);
        let mut trans_counts: VecDeque<u32> = VecDeque::with_capacity(size);
        let mut restriction_bits: VecDeque<u32> = VecDeque::new();

        let mut way_tag_coder = TagValueEncoder::new();
        let mut node_tag_coder = TagValueEncoder::new();
        let mut node_idx_diff = NoisyDiffEncoder::new();
        let mut node_ele_diff = NoisyDiffEncoder::new();
        let mut ext_lon_diff = NoisyDiffEncoder::new();
        let mut ext_lat_diff = NoisyDiffEncoder::new();
        let mut trans_ele_diff = NoisyDiffEncoder::new();

        let mut net_data_size: usize = 0;
        let mut bc = StatBitWriter::with_capacity(self.data.len() + 64);

        for pass in 1..=3 {
            if pass < 3 {
                net_data_size = self.fapos.last().map_or(0, |&p| p as usize);
            }
            bc.clear();

            way_tag_coder.begin_pass(bc.inner_mut());
            node_tag_coder.begin_pass(bc.inner_mut());
            node_idx_diff.begin_pass(&mut bc);
            node_ele_diff.begin_pass(&mut bc);
            ext_lon_diff.begin_pass(&mut bc);
            ext_lat_diff.begin_pass(&mut bc);
            trans_ele_diff.begin_pass(&mut bc);

            bc.encode_noisy_number(size as u32, 5);
            bc.encode_sorted_array(&self.faid, 0x2000_0000);
            bc.encode_noisy_number(net_data_size as u32, 10);

            let mut last_selev: i32 = 0;

            for n in 0..size {
                let start = self.start_pos(n);
                let end = self.fapos[n] as usize;
                let c = expand_morton(self.lon_base, self.lat_base, self.faid[n]);
                let (ilon, ilat) = (c.ilon, c.ilat);

                if start == end {
                    bc.encode_var_bits(13); // empty node escape (delta files)
                    continue;
                }

                let mut r = ByteReader::new(&self.data[start..end]);

                // Turn restrictions
                while r.read_bool()? {
                    let exceptions = r.read_i16()?;
                    if exceptions != 0 {
                        bc.encode_var_bits(2);
                        bc.encode_noisy_number(10, 5);
                        bc.encode_bounded(1023, (exceptions as u32) & 1023);
                    }
                    bc.encode_var_bits(1);
                    let rbits = if pass == 1 {
                        0
                    } else {
                        restriction_bits.pop_front().unwrap_or(0)
                    };
                    bc.encode_noisy_number(rbits, 5);
                    let b0 = bc.bit_position();
                    bc.encode_bit(r.read_bool()?); // isPositive
                    for base in [ilon, ilat, ilon, ilat] {
                        bc.encode_noisy_diff(offset_from(base, r.read_i32()?)?, 10);
                    }
                    if pass < 3 {
                        restriction_bits.push_back((bc.bit_position() - b0) as u32);
                    }
                }
                bc.encode_var_bits(0);

                let selev = i32::from(r.read_i16()?);
                node_ele_diff.encode_signed(selev - last_selev, &mut bc);
                last_selev = selev;

                let node_tags = r.read_var_bytes()?;
                node_tag_coder.encode_tag_value_set(node_tags, bc.inner_mut());

                let expected_links = if pass == 1 {
                    0
                } else {
                    link_counts.pop_front().unwrap_or(0)
                };
                bc.encode_noisy_number(expected_links, 1);

                let mut nlinks = 0u32;
                while r.has_more_data() {
                    let start_ptr = r.position();
                    let end_ptr = r.get_end_pointer()?;
                    let link_body = r.read_data_until(end_ptr)?.unwrap_or(&[]);
                    let mut lr = ByteReader::new(link_body);

                    let ilon_link = add_offset(ilon, lr.read_var_i32()?)?;
                    let ilat_link = add_offset(ilat, lr.read_var_i32()?)?;

                    let sizecode = lr.read_var_u32()?;
                    let is_reverse = (sizecode & 1) != 0;
                    let desc_size = (sizecode >> 1) as usize;
                    let description = (desc_size > 0)
                        .then(|| lr.read_bytes(desc_size))
                        .transpose()?;

                    let dlon = ilon_link.wrapping_sub(self.lon_base) as u32;
                    let dlat = ilat_link.wrapping_sub(self.lat_base) as u32;
                    let internal_idx = if dlon < 0x8000 && dlat < 0x8000 {
                        id_map.get(&shrink_morton_delta(dlon, dlat)).copied()
                    } else {
                        None
                    };
                    if is_reverse && internal_idx.is_some() {
                        net_data_size = net_data_size.saturating_sub(end_ptr - start_ptr);
                        continue;
                    }
                    nlinks += 1;

                    if let Some(node_idx) = internal_idx {
                        if node_idx == n {
                            return Err(CodecError::SelfReference(n));
                        }
                        node_idx_diff.encode_signed(node_idx as i32 - n as i32, &mut bc);
                    } else {
                        node_idx_diff.encode_signed(0, &mut bc);
                        bc.encode_bit(is_reverse);
                        ext_lon_diff.encode_signed(offset_from(ilon, ilon_link)?, &mut bc);
                        ext_lat_diff.encode_signed(offset_from(ilat, ilat_link)?, &mut bc);
                    }

                    way_tag_coder.encode_tag_value_set(description, bc.inner_mut());

                    if !is_reverse {
                        let geometry = lr
                            .has_more_data()
                            .then(|| lr.read_bytes(lr.remaining()))
                            .transpose()?;
                        let expected_trans = if pass == 1 {
                            0
                        } else {
                            trans_counts.pop_front().unwrap_or(0)
                        };
                        bc.encode_var_bits(expected_trans);
                        let mut count = (expected_trans + 1) as i32;
                        let mut actual_trans = 0u32;

                        if let Some(geom) = geometry {
                            let mut dlon_remaining = offset_from(ilon, ilon_link)?;
                            let mut dlat_remaining = offset_from(ilat, ilat_link)?;
                            let mut gr = ByteReader::new(geom);
                            while gr.has_more_data() {
                                actual_trans += 1;
                                let dlon = gr.read_var_i32()?;
                                let dlat = gr.read_var_i32()?;
                                bc.encode_predicted_value(dlon, dlon_remaining / count);
                                bc.encode_predicted_value(dlat, dlat_remaining / count);
                                dlon_remaining = offset_from(dlon, dlon_remaining)?;
                                dlat_remaining = offset_from(dlat, dlat_remaining)?;
                                if count > 1 {
                                    count -= 1;
                                }
                                trans_ele_diff.encode_signed(gr.read_var_i32()?, &mut bc);
                            }
                        }
                        if pass < 3 {
                            trans_counts.push_back(actual_trans);
                        }
                    }
                }
                if pass < 3 {
                    link_counts.push_back(nlinks);
                }
            }

            if pass == 3 {
                return Ok(bc.finish());
            }
        }
        unreachable!()
    }

    fn resolve_frame(a: &Self, b: &Self) -> Result<(i32, i32, i32)> {
        match (a.cell_size > 0, b.cell_size > 0) {
            (true, true) => {
                if a.lon_base != b.lon_base
                    || a.lat_base != b.lat_base
                    || a.cell_size != b.cell_size
                {
                    return Err(CodecError::CorruptData(
                        "mismatched tile frames in delta operation".into(),
                    ));
                }
                Ok((a.lon_base, a.lat_base, a.cell_size))
            }
            (true, false) => Ok((a.lon_base, a.lat_base, a.cell_size)),
            (false, true) => Ok((b.lon_base, b.lat_base, b.cell_size)),
            (false, false) => Ok((0, 0, 0)),
        }
    }

    /// Computes a delta micro-cache representing `base -> updated` (port of `MicroCache.calcDelta`).
    pub fn calc_delta(base: &Self, updated: &Self) -> Result<Self> {
        let (lon_base, lat_base, cell_size) = Self::resolve_frame(base, updated)?;
        if cell_size == 0 {
            return Ok(Self::empty_non_virgin());
        }
        let mut builder = MicroCacheBuilder::from_frame(lon_base, lat_base, cell_size);
        let (mut idx1, mut idx2) = (0usize, 0usize);
        while idx1 < base.len() || idx2 < updated.len() {
            let id1 = base.faid.get(idx1).copied().unwrap_or(u32::MAX);
            let id2 = updated.faid.get(idx2).copied().unwrap_or(u32::MAX);
            if id1 >= id2 {
                let slice2 = updated.node_slice(idx2);
                idx2 += 1;
                if id1 == id2 {
                    let slice1 = base.node_slice(idx1);
                    idx1 += 1;
                    if slice1 == slice2 {
                        continue;
                    }
                }
                builder.push_raw_node(id2, slice2);
            } else {
                idx1 += 1;
                builder.push_raw_node(id1, &[]);
            }
        }
        Ok(builder.finish())
    }

    /// Applies a `delta` micro-cache onto `base` (port of `MicroCache.addDelta`).
    pub fn add_delta(base: &Self, delta: &Self, keep_empty_nodes: bool) -> Result<Self> {
        let (lon_base, lat_base, cell_size) = Self::resolve_frame(base, delta)?;
        if cell_size == 0 {
            return Ok(Self::empty_non_virgin());
        }
        let mut builder = MicroCacheBuilder::from_frame(lon_base, lat_base, cell_size);
        let (mut idx1, mut idx2) = (0usize, 0usize);
        while idx1 < base.len() || idx2 < delta.len() {
            let id1 = base.faid.get(idx1).copied().unwrap_or(u32::MAX);
            let id2 = delta.faid.get(idx2).copied().unwrap_or(u32::MAX);
            if id1 >= id2 {
                let slice2 = delta.node_slice(idx2);
                idx2 += 1;
                if keep_empty_nodes || !slice2.is_empty() {
                    builder.push_raw_node(id2, slice2);
                }
                if id1 == id2 {
                    idx1 += 1;
                }
            } else {
                builder.push_raw_node(id1, base.node_slice(idx1));
                idx1 += 1;
            }
        }
        Ok(builder.finish())
    }
}

/// Builder for constructing a `MicroCache` node-by-node (used by `WayLinker` & delta tools).
#[derive(Debug)]
pub struct MicroCacheBuilder {
    lon_base: i32,
    lat_base: i32,
    cell_size: i32,
    faid: Vec<u32>,
    fapos: Vec<u32>,
    writer: ByteWriter,
}

impl MicroCacheBuilder {
    pub fn new(lon_idx: i32, lat_idx: i32, divisor: i32) -> Self {
        let divisor = divisor.max(1);
        let cell_size = 1_000_000 / divisor;
        Self::from_frame(
            lon_idx.wrapping_mul(cell_size),
            lat_idx.wrapping_mul(cell_size),
            cell_size,
        )
    }

    fn from_frame(lon_base: i32, lat_base: i32, cell_size: i32) -> Self {
        Self {
            lon_base,
            lat_base,
            cell_size,
            faid: Vec::new(),
            fapos: Vec::new(),
            writer: ByteWriter::new(),
        }
    }

    pub fn shrink_id(&self, id64: u64) -> u32 {
        shrink_morton(self.lon_base, self.lat_base, id64)
    }

    pub fn writer_mut(&mut self) -> &mut ByteWriter {
        &mut self.writer
    }

    pub fn finish_node(&mut self, id64: u64) {
        self.faid.push(self.shrink_id(id64));
        self.fapos.push(self.writer.len() as u32);
    }

    pub fn push_raw_node(&mut self, id32: u32, raw_body: &[u8]) {
        self.writer.write_bytes(raw_body);
        self.faid.push(id32);
        self.fapos.push(self.writer.len() as u32);
    }

    pub fn finish(self) -> MicroCache {
        MicroCache {
            lon_base: self.lon_base,
            lat_base: self.lat_base,
            cell_size: self.cell_size,
            faid: self.faid,
            fapos: self.fapos,
            data: self.writer.into_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_util::BitWriter;

    fn encode_tags(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut w = BitWriter::new();
        let mut last = 0u32;
        for &(i, v) in pairs {
            w.encode_var_bits(i - last);
            w.encode_var_bits(v);
            last = i;
        }
        w.encode_var_bits(0);
        w.finish()
    }

    #[test]
    fn micro_cache_encode_decode_round_trip() {
        let divisor = 32;
        let lon_idx = 188 * 32 + 23;
        let lat_idx = 140 * 32;
        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);

        let base_lon = lon_idx * (1_000_000 / divisor);
        let base_lat = lat_idx * (1_000_000 / divisor);
        let n0 = RawCoord::new(base_lon + 100, base_lat + 200);
        let n1 = RawCoord::new(base_lon + 500, base_lat + 600);
        let ext = RawCoord::new(base_lon + 40_000, base_lat + 600);

        let way_desc = encode_tags(&[(1, 2), (4, 1)]);
        let node_desc = encode_tags(&[(3, 1)]);

        assert!(builder.shrink_id(n0.pack_id()) < builder.shrink_id(n1.pack_id()));

        {
            let w = builder.writer_mut();
            w.write_bool(true);
            w.write_i16(4);
            w.write_bool(false);
            w.write_i32(n0.ilon - 50);
            w.write_i32(n0.ilat - 50);
            w.write_i32(n1.ilon);
            w.write_i32(n1.ilat);
            w.write_bool(false);
            w.write_i16(400);
            w.write_var_bytes(Some(&node_desc));

            let ph = w.write_size_placeholder();
            w.write_var_i32(n1.ilon - n0.ilon);
            w.write_var_i32(n1.ilat - n0.ilat);
            w.write_mode_and_desc(false, Some(&way_desc));
            w.write_var_i32(200);
            w.write_var_i32(150);
            w.write_var_i32(4);
            w.inject_size(ph);
        }
        builder.finish_node(n0.pack_id());

        {
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(420);
            w.write_var_bytes(None);

            let ph = w.write_size_placeholder();
            w.write_var_i32(ext.ilon - n1.ilon);
            w.write_var_i32(ext.ilat - n1.ilat);
            w.write_mode_and_desc(false, Some(&way_desc));
            w.inject_size(ph);

            let ph = w.write_size_placeholder();
            w.write_var_i32(n0.ilon - n1.ilon);
            w.write_var_i32(n0.ilat - n1.ilat);
            w.write_mode_and_desc(true, None);
            w.inject_size(ph);
        }
        builder.finish_node(n1.pack_id());

        let mc = builder.finish();
        let encoded = mc.encode().unwrap();
        let decoded = MicroCache::decode(&encoded, lon_idx, lat_idx, divisor, None, None).unwrap();

        assert_eq!(decoded.len(), mc.len());
        assert_eq!(decoded.node_slice(0), mc.node_slice(0));
        assert_eq!(decoded.node_slice(1), mc.node_slice(1));
        assert_eq!(decoded.get_node(n0.pack_id()), Some(mc.node_slice(0)));
        assert!(decoded.get_node(ext.pack_id()).is_none());
    }

    #[test]
    fn micro_cache_rejects_zero_divisor_and_corrupt_streams() {
        // Zero/negative divisor never panics
        assert!(MicroCache::decode(&[0u8; 8], 0, 0, 0, None, None).is_err());
        assert!(MicroCache::decode(&[0u8; 8], 0, 0, -32, None, None).is_err());
        let empty = MicroCache::empty(0, 0, 0);
        assert!(empty.is_empty());

        // 16 KiB of 0xFF must return Err instead of stack overflow
        let ff_16k = vec![0xFFu8; 16 * 1024];
        assert!(MicroCache::decode(&ff_16k, 0, 0, 32, None, None).is_err());

        // The number of nodes comes from the file, and equal ones take no space in it.
        let nodes = |count: usize, bytes: usize| {
            let mut w = StatBitWriter::new();
            for _ in 0..2 {
                w.inner_mut().encode_bit(false); // empty tag tree
                w.inner_mut().encode_var_bits(0);
            }
            for _ in 0..5 {
                w.encode_var_bits(0);
            }
            w.encode_noisy_number(count as u32, 5);
            let mut encoded = w.finish();
            encoded.resize(bytes, 0);
            MicroCache::decode(&encoded, 0, 0, 32, None, None).unwrap_err().to_string()
        };
        for (count, bytes) in [(MAX_NODES + 1, 1 << 20), (100_000_000, 16 << 20), (2_001, 1_000)] {
            let err = nodes(count, bytes);
            assert!(err.contains(&format!("size={count}")), "{count} nodes: {err}");
        }

        // Craft a stream with trans_count = u32::MAX (must return Err, not div-by-zero panic)
        let mut w = StatBitWriter::new();
        w.inner_mut().encode_bit(false); // empty way tag tree
        w.inner_mut().encode_var_bits(0);
        w.inner_mut().encode_bit(false); // empty node tag tree
        w.inner_mut().encode_var_bits(0);
        for _ in 0..5 {
            w.encode_var_bits(0); // noisy_bits = 0 for all 5 diff coders
        }
        w.encode_noisy_number(1, 5); // size = 1 node
        w.encode_sorted_array(&[0], 0x2000_0000);
        w.encode_noisy_number(0, 10); // net_data_size
        w.encode_var_bits(0); // end features
        w.encode_noisy_diff(0, 0); // node ele diff
        // node tags: empty tree has 0-bit code
        w.encode_noisy_number(1, 1); // 1 link
        w.encode_noisy_diff(0, 0); // external link (diff = 0)
        w.encode_bit(false); // !is_reverse
        w.encode_noisy_diff(10, 0); // ext_lon_diff
        w.encode_noisy_diff(10, 0); // ext_lat_diff
        // way tags: empty tree has 0-bit code
        w.encode_var_bits(0x7fff_fffe); // max decodable var_bits trans_count (exceeds remaining bits)
        let corrupt = w.finish();
        let err = MicroCache::decode(&corrupt, 0, 0, 32, None, None).unwrap_err();
        assert!(err.to_string().contains("transfer node count"), "err={err}");
    }

    #[test]
    fn micro_cache_preserves_transfer_nodes_on_untagged_links_without_validator() {
        let divisor = 32;
        let lon_idx = 188 * 32;
        let lat_idx = 140 * 32;
        let base_lon = lon_idx * (1_000_000 / divisor);
        let base_lat = lat_idx * (1_000_000 / divisor);
        let n0 = RawCoord::new(base_lon + 100, base_lat + 100);
        let ext = RawCoord::new(base_lon + 40_000, base_lat + 100);

        let before_transfer;
        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        {
            let w = builder.writer_mut();
            w.write_bool(false); // no restrictions
            w.write_i16(100); // selev
            w.write_var_bytes(None); // no node tags
            let ph = w.write_size_placeholder();
            w.write_var_i32(ext.ilon - n0.ilon);
            w.write_var_i32(ext.ilat - n0.ilat);
            w.write_mode_and_desc(false, None); // untagged forward link!
            before_transfer = w.len();
            w.write_var_i32(1000); // transfer node dlon
            w.write_var_i32(500); // transfer node dlat
            w.write_var_i32(4); // transfer node ele_diff
            w.inject_size(ph);
        }
        builder.finish_node(n0.pack_id());

        let mc = builder.finish();
        let encoded = mc.encode().unwrap();
        // A transfer node that reads past EOF must never reach the visitor.
        let mut visitor = CacheDecodeVisitor::default();
        let truncated = &encoded[..encoded.len() - 1];
        assert!(
            decode_micro_cache(truncated, lon_idx, lat_idx, divisor, None, None, &mut visitor)
                .is_err()
        );
        assert_eq!(visitor.writer.len(), before_transfer);

        let decoded = MicroCache::decode(&encoded, lon_idx, lat_idx, divisor, None, None).unwrap();
        assert_eq!(decoded.node_slice(0), mc.node_slice(0));
    }

    #[test]
    fn micro_cache_lifo_reverse_order_and_morton_aliasing_guard() {
        let divisor = 32;
        let lon_idx = 188 * 32 + 5;
        let lat_idx = 140 * 32 + 5;
        let cell = 1_000_000 / divisor;
        let base_lon = lon_idx * cell;
        let base_lat = lat_idx * cell;

        // 4 internal nodes; nodes 0, 1, 2 all link forward to node 3, so node 3 must receive
        // synthesized reverse links in strict LIFO order: 2, 1, 0.
        let n0 = RawCoord::new(base_lon + 100, base_lat + 100);
        let n1 = RawCoord::new(base_lon + 200, base_lat + 100);
        let n2 = RawCoord::new(base_lon + 300, base_lat + 100);
        let n3 = RawCoord::new(base_lon + 400, base_lat + 100);
        // External coordinates that share low 15 bits with n0 (+0x8000) and negative offset!
        let ext_alias_pos = RawCoord::new(n0.ilon + 0x8000, n0.ilat);
        let ext_alias_neg = RawCoord::new(base_lon - 100, base_lat + 100);

        let way_desc = encode_tags(&[(1, 2)]);
        let mut builder = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        let nodes = [n0, n1, n2, n3];
        let mut sorted: Vec<(u32, usize)> = nodes
            .iter()
            .enumerate()
            .map(|(i, c)| (builder.shrink_id(c.pack_id()), i))
            .collect();
        sorted.sort_by_key(|&(id, _)| id);

        for &(_, orig) in &sorted {
            let c = nodes[orig];
            let w = builder.writer_mut();
            w.write_bool(false);
            w.write_i16(300);
            w.write_var_bytes(None);
            if orig < 3 {
                let ph = w.write_size_placeholder();
                w.write_var_i32(n3.ilon - c.ilon);
                w.write_var_i32(n3.ilat - c.ilat);
                w.write_mode_and_desc(false, Some(&way_desc));
                w.inject_size(ph);
                if orig == 0 {
                    // Add aliased external forward links from n0
                    for ext in [ext_alias_pos, ext_alias_neg] {
                        let ph2 = w.write_size_placeholder();
                        w.write_var_i32(ext.ilon - c.ilon);
                        w.write_var_i32(ext.ilat - c.ilat);
                        w.write_mode_and_desc(false, Some(&way_desc));
                        w.inject_size(ph2);
                    }
                }
            }
            builder.finish_node(c.pack_id());
        }

        let mc = builder.finish();
        let encoded = mc.encode().unwrap();
        let decoded = MicroCache::decode(&encoded, lon_idx, lat_idx, divisor, None, None).unwrap();

        // Check n3's synthesized reverse links arrive in exact LIFO order of sorted source indices
        let n3_raw = decoded.get_node(n3.pack_id()).unwrap();
        let mut r = ByteReader::new(n3_raw);
        assert!(!r.read_bool().unwrap());
        assert_eq!(r.read_i16().unwrap(), 300);
        assert!(r.read_var_bytes().unwrap().is_none());
        let mut rev_targets = Vec::new();
        while r.has_more_data() {
            let len = r.read_var_u32().unwrap() as usize;
            let end = r.position() + len;
            let dlon = r.read_var_i32().unwrap();
            let dlat = r.read_var_i32().unwrap();
            let sc = r.read_var_u32().unwrap();
            assert_eq!(sc & 1, 1, "expected synthesized reverse link");
            assert_eq!(r.position(), end);
            rev_targets.push(RawCoord::new(n3.ilon + dlon, n3.ilat + dlat));
        }
        let expected_lifo: Vec<RawCoord> = sorted
            .iter()
            .filter(|&&(_, orig)| orig < 3)
            .rev()
            .map(|&(_, orig)| nodes[orig])
            .collect();
        assert_eq!(rev_targets, expected_lifo, "LIFO reverse-link order mismatch");

        // Check n0's aliased external links survived as external (not mis-resolved as internal)
        let n0_raw = decoded.get_node(n0.pack_id()).unwrap();
        let mut r0 = ByteReader::new(n0_raw);
        assert!(!r0.read_bool().unwrap());
        let _ = r0.read_i16().unwrap();
        let _ = r0.read_var_bytes().unwrap();
        let mut n0_targets = Vec::new();
        while r0.has_more_data() {
            let len = r0.read_var_u32().unwrap() as usize;
            let end = r0.position() + len;
            let dlon = r0.read_var_i32().unwrap();
            let dlat = r0.read_var_i32().unwrap();
            let _ = r0.read_data_until(end).unwrap();
            n0_targets.push(RawCoord::new(n0.ilon + dlon, n0.ilat + dlat));
        }
        assert!(n0_targets.contains(&ext_alias_pos));
        assert!(n0_targets.contains(&ext_alias_neg));
    }

    #[test]
    fn swar_morton_matches_bit_loop_including_upper_bits() {
        let expand_ref = |lon_base: i32, lat_base: i32, mut id32: u32| -> RawCoord {
            let (mut dlon, mut dlat, mut bm) = (0i32, 0i32, 1i32);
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
        };
        let shrink_ref = |lon_base: i32, lat_base: i32, id64: u64| -> u32 {
            let c = RawCoord::from_packed_id(id64);
            let dlon = (c.ilon - lon_base) as u32;
            let dlat = (c.ilat - lat_base) as u32;
            let (mut id32, mut bm) = (0u32, 0x4000u32);
            while bm > 0 {
                id32 <<= 2;
                if (dlon & bm) != 0 {
                    id32 |= 1;
                }
                if (dlat & bm) != 0 {
                    id32 |= 2;
                }
                bm >>= 1;
            }
            id32
        };

        let (lon_base, lat_base) = (188_000_000, 140_000_000);
        // Test all single-bit patterns (including ignored bits 30..31) + dense patterns
        for bit in 0..32u32 {
            let id = 1u32 << bit;
            assert_eq!(
                expand_morton(lon_base, lat_base, id),
                expand_ref(lon_base, lat_base, id),
                "bit={bit}"
            );
        }
        for &id in &[0u32, 0x1555_5555, 0x2aaa_aaaa, 0x3fff_ffff, 0x5555_5555, 0xaaaa_aaaa, u32::MAX]
        {
            let c = expand_morton(lon_base, lat_base, id);
            assert_eq!(c, expand_ref(lon_base, lat_base, id), "id={id:#x}");
            let packed = c.pack_id();
            assert_eq!(
                shrink_morton(lon_base, lat_base, packed),
                shrink_ref(lon_base, lat_base, packed),
                "roundtrip id={id:#x}"
            );
            assert_eq!(shrink_morton(lon_base, lat_base, packed), id & 0x3fff_ffff);
        }
        // Negative / out-of-range deltas where upper bits are set
        for &(dlon, dlat) in &[(-1, 0), (0, -1), (0x8000, 0x12345), (-32768, 32768)] {
            let packed = RawCoord::new(lon_base + dlon, lat_base + dlat).pack_id();
            assert_eq!(
                shrink_morton(lon_base, lat_base, packed),
                shrink_ref(lon_base, lat_base, packed),
                "dlon={dlon} dlat={dlat}"
            );
        }
    }
}

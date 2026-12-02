//! MicroCache & MicroCache2 statistical tile decoder/encoder matching
//! `btools.codec.MicroCache` and `btools.codec.MicroCache2`.

use std::collections::{HashMap, VecDeque};

use brouter_util::{ByteReader, ByteWriter, RawCoord};

use crate::error::{CodecError, Result};
use crate::noisy_diff::{NoisyDiffDecoder, NoisyDiffEncoder};
use crate::stat_coder::{StatBitReader, StatBitWriter};
use crate::tag_value::{AccessType, TagValueDecoder, TagValueEncoder, TagValueValidator};
use crate::WaypointMatcher;

const DELETED_BIT: u32 = 0x8000_0000;
const POS_MASK: u32 = 0x7fff_ffff;

/// In-memory compact tile cache for a 1/32° (or legacy 1/80°) cell of OSM nodes.
///
/// Mirrors the exact internal wire format of `btools.codec.MicroCache2` so nodes
/// can be decoded from `.rd5`, queried via binary search (`get_and_clear`),
/// delta-diffed (`calc_delta` / `add_delta`), and re-encoded back to `.rd5`.
#[derive(Debug, Clone)]
pub struct MicroCache {
    lon_base: i32,
    lat_base: i32,
    cell_size: i32,
    faid: Vec<u32>,
    fapos: Vec<u32>,
    data: Vec<u8>,
    del_count: usize,
    del_bytes: usize,
    pub virgin: bool,
    pub ghost: bool,
}

impl MicroCache {
    /// Creates an empty micro-cache (used for cells with no OSM data).
    pub fn empty(lon_idx: i32, lat_idx: i32, divisor: i32) -> Self {
        let cell_size = 1_000_000 / divisor;
        Self {
            lon_base: lon_idx * cell_size,
            lat_base: lat_idx * cell_size,
            cell_size,
            faid: Vec::new(),
            fapos: Vec::new(),
            data: Vec::new(),
            del_count: 0,
            del_bytes: 0,
            virgin: true,
            ghost: false,
        }
    }

    pub fn empty_non_virgin() -> Self {
        Self {
            lon_base: 0,
            lat_base: 0,
            cell_size: 0,
            faid: Vec::new(),
            fapos: Vec::new(),
            data: Vec::new(),
            del_count: 0,
            del_bytes: 0,
            virgin: false,
            ghost: false,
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
    pub fn data_size(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn lon_base(&self) -> i32 {
        self.lon_base
    }

    #[inline]
    pub fn lat_base(&self) -> i32 {
        self.lat_base
    }

    #[inline]
    pub fn cell_size(&self) -> i32 {
        self.cell_size
    }

    /// Expands a 30-bit Morton-interleaved micro-cache ID into a 64-bit packed `RawCoord` ID.
    #[inline]
    pub fn expand_id(&self, mut id32: u32) -> u64 {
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
        RawCoord::new(self.lon_base + dlon, self.lat_base + dlat).pack_id()
    }

    /// Shrinks a 64-bit packed `RawCoord` ID into a 30-bit Morton-interleaved ID.
    #[inline]
    pub fn shrink_id(&self, id64: u64) -> u32 {
        let c = RawCoord::from_packed_id(id64);
        let dlon = (c.ilon - self.lon_base) as u32;
        let dlat = (c.ilat - self.lat_base) as u32;
        let mut id32 = 0u32;
        let mut bm = 0x4000u32;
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
    }

    #[inline]
    pub fn is_internal(&self, ilon: i32, ilat: i32) -> bool {
        ilon >= self.lon_base
            && ilon < self.lon_base + self.cell_size
            && ilat >= self.lat_base
            && ilat < self.lat_base + self.cell_size
    }

    #[inline]
    pub fn id_for_index(&self, i: usize) -> u64 {
        self.expand_id(self.faid[i])
    }

    #[inline]
    fn start_pos(&self, n: usize) -> usize {
        if n > 0 {
            (self.fapos[n - 1] & POS_MASK) as usize
        } else {
            0
        }
    }

    /// Returns the raw byte slice for node index `n` (ignoring deleted flag).
    #[inline]
    pub fn node_slice(&self, n: usize) -> &[u8] {
        let start = self.start_pos(n);
        let end = (self.fapos[n] & POS_MASK) as usize;
        &self.data[start..end]
    }

    /// Looks up `id64` by binary search, marks it consumed, and returns its serialized node body.
    pub fn get_and_clear(&mut self, id64: u64) -> Option<&[u8]> {
        if self.faid.is_empty() {
            return None;
        }
        let c = RawCoord::from_packed_id(id64);
        if !self.is_internal(c.ilon, c.ilat) {
            return None;
        }
        let target = self.shrink_id(id64);
        let idx = self.faid.binary_search(&target).ok()?;
        let pos = self.fapos[idx];
        if (pos & DELETED_BIT) != 0 {
            return None;
        }
        let start = self.start_pos(idx);
        let end = pos as usize;
        self.fapos[idx] = pos | DELETED_BIT;
        self.del_bytes += end - start;
        self.del_count += 1;
        Some(&self.data[start..end])
    }

    /// Compacts consumed nodes once `del_count > threshold`. Returns freed bytes.
    pub fn collect(&mut self, threshold: usize) -> usize {
        if self.del_count <= threshold {
            return 0;
        }
        self.virgin = false;
        let new_len = self.faid.len() - self.del_count;
        if new_len == 0 {
            self.faid.clear();
            self.fapos.clear();
            self.data.clear();
        } else {
            let mut nfaid = Vec::with_capacity(new_len);
            let mut nfapos = Vec::with_capacity(new_len);
            let mut ndata = Vec::with_capacity(self.data.len().saturating_sub(self.del_bytes));
            for i in 0..self.faid.len() {
                if (self.fapos[i] & DELETED_BIT) == 0 {
                    let start = self.start_pos(i);
                    let end = self.fapos[i] as usize;
                    ndata.extend_from_slice(&self.data[start..end]);
                    nfaid.push(self.faid[i]);
                    nfapos.push(ndata.len() as u32);
                }
            }
            self.faid = nfaid;
            self.fapos = nfapos;
            self.data = ndata;
        }
        let deleted = self.del_bytes;
        self.del_count = 0;
        self.del_bytes = 0;
        deleted
    }

    /// Restores a virgin ghosted cache so all nodes can be consumed again.
    pub fn un_ghost(&mut self) {
        self.ghost = false;
        self.del_count = 0;
        self.del_bytes = 0;
        for pos in &mut self.fapos {
            *pos &= POS_MASK;
        }
    }

    /// Decodes a statistically compressed `.rd5` MicroCache2 block.
    pub fn decode(
        encoded: &[u8],
        lon_idx: i32,
        lat_idx: i32,
        divisor: i32,
        mut way_validator: Option<&mut dyn TagValueValidator>,
        mut waypoint_matcher: Option<&mut dyn WaypointMatcher>,
    ) -> Result<Self> {
        if encoded.is_empty() {
            return Err(CodecError::CorruptData("empty encoded micro-cache block".into()));
        }
        let max_bits = encoded.len().saturating_mul(8);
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
        if bc.inner().bit_position() > max_bits || size > max_bits {
            return Err(CodecError::CorruptData(format!(
                "truncated micro-cache header (size={size}, max_bits={max_bits})"
            )));
        }
        let mut faid = vec![0u32; size];
        let mut fapos = vec![0u32; size];
        bc.decode_sorted_array(&mut faid, 29);

        let mut alon = vec![0i32; size];
        let mut alat = vec![0i32; size];
        let helper = Self {
            lon_base,
            lat_base,
            cell_size,
            faid: Vec::new(),
            fapos: Vec::new(),
            data: Vec::new(),
            del_count: 0,
            del_bytes: 0,
            virgin: true,
            ghost: false,
        };
        for n in 0..size {
            let c = RawCoord::from_packed_id(helper.expand_id(faid[n]));
            alon[n] = c.ilon;
            alat[n] = c.ilat;
        }

        let net_data_size = bc.decode_noisy_number(10) as usize;
        let mut writer = ByteWriter::with_capacity(net_data_size);
        let mut valid_bits = vec![false; size];
        let mut reverse_links: Vec<Vec<usize>> = vec![Vec::new(); size];

        let mut selev: i32 = 0;
        for n in 0..size {
            let ilon = alon[n];
            let ilat = alat[n];

            let mut tr_exceptions: i16 = 0;
            let mut feature_id = bc.decode_var_bits();
            if feature_id == 13 {
                // Empty node escape (delta files only)
                fapos[n] = writer.len() as u32;
                valid_bits[n] = true;
                continue;
            }
            while feature_id != 0 {
                let bit_size = bc.decode_noisy_number(5);
                if feature_id == 2 {
                    tr_exceptions = bc.decode_bounded(1023) as i16;
                } else if feature_id == 1 {
                    writer.write_bool(true);
                    writer.write_i16(tr_exceptions);
                    tr_exceptions = 0;
                    writer.write_bool(bc.decode_bit()); // isPositive
                    writer.write_i32(ilon + bc.decode_noisy_diff(10)); // fromLon
                    writer.write_i32(ilat + bc.decode_noisy_diff(10)); // fromLat
                    writer.write_i32(ilon + bc.decode_noisy_diff(10)); // toLon
                    writer.write_i32(ilat + bc.decode_noisy_diff(10)); // toLat
                } else {
                    for _ in 0..bit_size {
                        bc.decode_bit();
                    }
                }
                feature_id = bc.decode_var_bits();
            }
            writer.write_bool(false);

            selev = selev.wrapping_add(node_ele_diff.decode_signed(&mut bc));
            writer.write_i16(selev as i16);
            let node_tags = node_tag_coder.decode_tag_value_set(bc.inner_mut());
            writer.write_var_bytes(node_tags.map(|w| w.data.as_ref()));

            let links = bc.decode_noisy_number(1);
            for _ in 0..links {
                let diff = node_idx_diff.decode_signed(&mut bc);
                let node_idx_signed = n as i64 + i64::from(diff);
                if node_idx_signed < 0 || node_idx_signed >= size as i64 {
                    return Err(CodecError::CorruptData(format!(
                        "internal node index out of range: {node_idx_signed} (size {size})"
                    )));
                }
                let node_idx = node_idx_signed as usize;

                let (is_reverse, mut dlon_remaining, mut dlat_remaining) = if node_idx != n {
                    (false, alon[node_idx] - ilon, alat[node_idx] - ilat)
                } else {
                    let rev = bc.decode_bit();
                    let dlon = ext_lon_diff.decode_signed(&mut bc);
                    let dlat = ext_lat_diff.decode_signed(&mut bc);
                    (rev, dlon, dlat)
                };

                let way_tags = way_tag_coder.decode_tag_value_set(bc.inner_mut());
                let link_valid = way_tags.is_some() || way_validator.is_none();

                let mut size_offset = 0usize;
                if link_valid {
                    size_offset = writer.write_size_placeholder();
                    writer.write_var_i32(dlon_remaining);
                    writer.write_var_i32(dlat_remaining);

                    valid_bits[n] = true;
                    if node_idx != n {
                        // Internal forward link -> synthesize reverse link at target node
                        reverse_links[node_idx].push(n);
                        valid_bits[node_idx] = true;
                    }
                    writer.write_mode_and_desc(is_reverse, way_tags.map(|w| w.data.as_ref()));
                }

                if !is_reverse {
                    let ilon_target = ilon + dlon_remaining;
                    let ilat_target = ilat + dlat_remaining;

                    let mut active_matcher = false;
                    if let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut())
                        && wt.access_type >= AccessType::Normal {
                            let use_as_start = match way_validator.as_deref_mut() {
                                Some(v) => v.check_start_way(&wt.data),
                                None => true,
                            };
                            if m.start(ilon, ilat, ilon_target, ilat_target, use_as_start) {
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
                            writer.write_var_i32(dlon);
                            writer.write_var_i32(dlat);
                            writer.write_var_i32(ele_diff);
                        }
                        if active_matcher
                            && let Some(m) = waypoint_matcher.as_deref_mut() {
                                m.transfer_node(
                                    ilon_target - dlon_remaining,
                                    ilat_target - dlat_remaining,
                                );
                            }
                    }
                    if active_matcher
                        && let Some(m) = waypoint_matcher.as_deref_mut() {
                            m.end();
                        }
                } else if let (Some(wt), Some(m)) = (way_tags, waypoint_matcher.as_deref_mut())
                    && wt.access_type >= AccessType::Normal
                {
                    let ilon_target = ilon + dlon_remaining;
                    let ilat_target = ilat + dlat_remaining;
                    let use_as_start = match way_validator.as_deref_mut() {
                        Some(v) => v.check_start_way(&wt.data),
                        None => true,
                    };
                    if m.start(ilon, ilat, ilon_target, ilat_target, use_as_start) {
                        m.end();
                    }
                }

                if link_valid {
                    writer.inject_size(size_offset);
                }
            }
            fapos[n] = writer.len() as u32;
            if bc.inner().bit_position() > max_bits {
                return Err(CodecError::CorruptData(
                    "truncated micro-cache bit stream".into(),
                ));
            }
        }
        if bc.inner().bit_position() > max_bits {
            return Err(CodecError::CorruptData(
                "truncated micro-cache bit stream".into(),
            ));
        }

        // Rebuild final contiguous buffer with synthesized internal reverse links appended
        // matching MicroCache2's LIFO LinkedListContainer order!
        let old_data = writer.into_vec();
        let mut final_data = ByteWriter::with_capacity(old_data.len() + size * 8);
        let mut final_faid = Vec::with_capacity(size);
        let mut final_fapos = Vec::with_capacity(size);

        let mut start_pos = 0usize;
        for n in 0..size {
            let end_pos = fapos[n] as usize;
            if valid_bits[n] {
                final_data.write_bytes(&old_data[start_pos..end_pos]);

                // LinkedListContainer prepends elements, so iteration order is LIFO (reversed).
                for &src_idx in reverse_links[n].iter().rev() {
                    let size_offset = final_data.write_size_placeholder();
                    final_data.write_var_i32(alon[src_idx] - alon[n]);
                    final_data.write_var_i32(alat[src_idx] - alat[n]);
                    final_data.write_mode_and_desc(true, None);
                    final_data.inject_size(size_offset);
                }

                final_faid.push(faid[n]);
                final_fapos.push(final_data.len() as u32);
            }
            start_pos = end_pos;
        }

        Ok(Self {
            lon_base,
            lat_base,
            cell_size,
            faid: final_faid,
            fapos: final_fapos,
            data: final_data.into_vec(),
            del_count: 0,
            del_bytes: 0,
            virgin: true,
            ghost: false,
        })
    }

    /// Statistically encodes this micro-cache into the `.rd5` MicroCache2 wire format.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let size = self.faid.len();
        let mut id_map: HashMap<u64, usize> = HashMap::with_capacity(size);
        for n in 0..size {
            id_map.insert(self.expand_id(self.faid[n]), n);
        }

        let mut link_counts: VecDeque<u32> = VecDeque::new();
        let mut trans_counts: VecDeque<u32> = VecDeque::new();
        let mut restriction_bits: VecDeque<u32> = VecDeque::new();

        let mut way_tag_coder = TagValueEncoder::new();
        let mut node_tag_coder = TagValueEncoder::new();
        let mut node_idx_diff = NoisyDiffEncoder::new();
        let mut node_ele_diff = NoisyDiffEncoder::new();
        let mut ext_lon_diff = NoisyDiffEncoder::new();
        let mut ext_lat_diff = NoisyDiffEncoder::new();
        let mut trans_ele_diff = NoisyDiffEncoder::new();

        let mut net_data_size: usize = 0;

        for pass in 1..=3 {
            if pass < 3 {
                net_data_size = if size > 0 {
                    (self.fapos[size - 1] & POS_MASK) as usize
                } else {
                    0
                };
            }

            let mut bc = StatBitWriter::with_capacity(self.data.len() + 64);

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
                let end = (self.fapos[n] & POS_MASK) as usize;
                let c = RawCoord::from_packed_id(self.expand_id(self.faid[n]));
                let ilon = c.ilon;
                let ilat = c.ilat;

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
                    bc.encode_noisy_diff(r.read_i32()? - ilon, 10);
                    bc.encode_noisy_diff(r.read_i32()? - ilat, 10);
                    bc.encode_noisy_diff(r.read_i32()? - ilon, 10);
                    bc.encode_noisy_diff(r.read_i32()? - ilat, 10);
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

                    let ilon_link = ilon + lr.read_var_i32()?;
                    let ilat_link = ilat + lr.read_var_i32()?;

                    let sizecode = lr.read_var_u32()?;
                    let is_reverse = (sizecode & 1) != 0;
                    let desc_size = (sizecode >> 1) as usize;
                    let description = if desc_size > 0 {
                        Some(lr.read_bytes(desc_size)?)
                    } else {
                        None
                    };

                    let link64 = RawCoord::new(ilon_link, ilat_link).pack_id();
                    let internal_idx = id_map.get(&link64).copied();
                    let is_internal = internal_idx.is_some();

                    if is_reverse && is_internal {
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
                        ext_lon_diff.encode_signed(ilon_link - ilon, &mut bc);
                        ext_lat_diff.encode_signed(ilat_link - ilat, &mut bc);
                    }

                    way_tag_coder.encode_tag_value_set(description, bc.inner_mut());

                    if !is_reverse {
                        let geometry = if lr.has_more_data() {
                            Some(lr.read_bytes(lr.remaining())?)
                        } else {
                            None
                        };
                        let expected_trans = if pass == 1 {
                            0
                        } else {
                            trans_counts.pop_front().unwrap_or(0)
                        };
                        bc.encode_var_bits(expected_trans);
                        let mut count = (expected_trans + 1) as i32;
                        let mut actual_trans = 0u32;

                        if let Some(geom) = geometry {
                            let mut dlon_remaining = ilon_link - ilon;
                            let mut dlat_remaining = ilat_link - ilat;
                            let mut gr = ByteReader::new(geom);
                            while gr.has_more_data() {
                                actual_trans += 1;
                                let dlon = gr.read_var_i32()?;
                                let dlat = gr.read_var_i32()?;
                                bc.encode_predicted_value(dlon, dlon_remaining / count);
                                bc.encode_predicted_value(dlat, dlat_remaining / count);
                                dlon_remaining -= dlon;
                                dlat_remaining -= dlat;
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
        let mut idx1 = 0usize;
        let mut idx2 = 0usize;
        while idx1 < base.len() || idx2 < updated.len() {
            let id1 = if idx1 < base.len() {
                base.faid[idx1]
            } else {
                u32::MAX
            };
            let id2 = if idx2 < updated.len() {
                updated.faid[idx2]
            } else {
                u32::MAX
            };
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
                builder.push_raw_node(id1, &[]); // empty node marks deletion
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
        let mut idx1 = 0usize;
        let mut idx2 = 0usize;
        while idx1 < base.len() || idx2 < delta.len() {
            let id1 = if idx1 < base.len() {
                base.faid[idx1]
            } else {
                u32::MAX
            };
            let id2 = if idx2 < delta.len() {
                delta.faid[idx2]
            } else {
                u32::MAX
            };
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
                let slice1 = base.node_slice(idx1);
                idx1 += 1;
                builder.push_raw_node(id1, slice1);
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
        let cell_size = 1_000_000 / divisor;
        Self::from_frame(lon_idx * cell_size, lat_idx * cell_size, cell_size)
    }

    pub fn from_frame(lon_base: i32, lat_base: i32, cell_size: i32) -> Self {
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
        let c = RawCoord::from_packed_id(id64);
        let dlon = (c.ilon - self.lon_base) as u32;
        let dlat = (c.ilat - self.lat_base) as u32;
        let mut id32 = 0u32;
        let mut bm = 0x4000u32;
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
            del_count: 0,
            del_bytes: 0,
            virgin: true,
            ghost: false,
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

        // Ensure sorted by shrunk Morton ID
        assert!(builder.shrink_id(n0.pack_id()) < builder.shrink_id(n1.pack_id()));

        // Node 0: 1 turn restriction + 1 internal forward link to n1 with 1 transfer node
        {
            let w = builder.writer_mut();
            w.write_bool(true); // has turn restriction
            w.write_i16(4); // exceptions
            w.write_bool(false); // negative restriction
            w.write_i32(n0.ilon - 50);
            w.write_i32(n0.ilat - 50);
            w.write_i32(n1.ilon);
            w.write_i32(n1.ilat);
            w.write_bool(false); // end of turn restrictions
            w.write_i16(400); // elevation 100.0m
            w.write_var_bytes(Some(&node_desc));

            // Forward internal link n0 -> n1 with 1 intermediate point
            let ph = w.write_size_placeholder();
            w.write_var_i32(n1.ilon - n0.ilon);
            w.write_var_i32(n1.ilat - n0.ilat);
            w.write_mode_and_desc(false, Some(&way_desc));
            w.write_var_i32(200); // dlon
            w.write_var_i32(150); // dlat
            w.write_var_i32(4); // delev
            w.inject_size(ph);
        }
        builder.finish_node(n0.pack_id());

        // Node 1: 1 external forward link to ext + reverse link back to n0
        {
            let w = builder.writer_mut();
            w.write_bool(false); // no turn restrictions
            w.write_i16(420); // elevation 105.0m
            w.write_var_bytes(None);

            // External forward link n1 -> ext
            let ph = w.write_size_placeholder();
            w.write_var_i32(ext.ilon - n1.ilon);
            w.write_var_i32(ext.ilat - n1.ilat);
            w.write_mode_and_desc(false, Some(&way_desc));
            w.inject_size(ph);

            // Internal reverse link n1 -> n0 (will be stripped on encode and re-synthesized on decode)
            let ph = w.write_size_placeholder();
            w.write_var_i32(n0.ilon - n1.ilon);
            w.write_var_i32(n0.ilat - n1.ilat);
            w.write_mode_and_desc(true, None);
            w.inject_size(ph);
        }
        builder.finish_node(n1.pack_id());

        let mc = builder.finish();
        let encoded = mc.encode().unwrap();
        let mut decoded = MicroCache::decode(&encoded, lon_idx, lat_idx, divisor, None, None).unwrap();

        assert_eq!(decoded.len(), mc.len());
        assert_eq!(decoded.node_slice(0), mc.node_slice(0));
        assert_eq!(decoded.node_slice(1), mc.node_slice(1));

        // Test get_and_clear + collect + un_ghost
        assert!(decoded.get_and_clear(n0.pack_id()).is_some());
        assert!(decoded.get_and_clear(n0.pack_id()).is_none());
        decoded.un_ghost();
        assert!(decoded.get_and_clear(n0.pack_id()).is_some());
        let freed = decoded.collect(0);
        assert!(freed > 0);
        assert_eq!(decoded.len(), 1);
    }
}

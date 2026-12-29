//! Huffman-coded OSM tag-set dictionary matching `btools.codec.TagValueCoder`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use brouter_util::{BitReader, BitWriter, FastBuildHasher};

use crate::error::{CodecError, Result};

const MAX_TREE_DEPTH: usize = 64;
const LUT_BITS: u32 = 8;
const LUT_SIZE: usize = 1 << LUT_BITS;
const LEAF_FLAG: u32 = 1u32 << 31;
const LEN_SHIFT: u32 = 24;
const LEN_MASK: u32 = 0x7f;
const INDEX_MASK: u32 = 0x00ff_ffff;
const NONE_LEAF: u32 = LEAF_FLAG | INDEX_MASK;
const MAX_ARENA_ENTRIES: usize = 1 << 20;

/// Access classification returned by a `TagValueValidator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum AccessType {
    /// Forbidden / inaccessible — way can be dropped entirely.
    Forbidden = 0,
    /// Routable but cannot be used for waypoint matching.
    NoMatching = 1,
    /// Normally routable and matchable.
    Normal = 2,
}

/// Decoded tag description wrapper matching `btools.codec.TagValueWrapper`.
#[derive(Debug, Clone)]
pub struct TagValueWrapper {
    pub data: Arc<[u8]>,
    pub access_type: AccessType,
    /// Position among the usable sets of the tile's dictionary.
    pub dictionary_idx: u32,
}

/// Encoded tag set reduced to the lookups a profile uses, with its access type.
pub type UsableTags = (Arc<[u8]>, AccessType);

/// Profile-driven validator/filter used while decoding `.rd5` way tag dictionaries.
pub trait TagValueValidator {
    fn access_type(&mut self, tag_value_set: &[u8]) -> AccessType;
    fn unify(&mut self, tag_value_set: &[u8]) -> Arc<[u8]>;
    fn is_lookup_idx_used(&self, idx: usize) -> bool;
    fn check_start_way(&mut self, tag_value_set: &[u8]) -> bool;

    /// Reduces a complete tag set, given as `(lookup index, value)` pairs, to the lookups in use.
    /// Returns it encoded, with its access type, unless it ends up empty or forbidden.
    fn filter(
        &mut self,
        tags: &[(u32, u32)],
        scratch: &mut BitWriter,
    ) -> Option<UsableTags> {
        scratch.clear();
        let mut last_used_idx = 0;
        for &(idx, value) in tags {
            if self.is_lookup_idx_used(idx as usize) {
                scratch.encode_var_bits(idx - last_used_idx);
                scratch.encode_var_bits(value);
                last_used_idx = idx;
            }
        }
        if last_used_idx == 0 {
            return None;
        }
        scratch.encode_var_bits(0);
        // Preserve unify() BEFORE access_type() so WayEvaluator::ptr_cache hits on
        // the canonical unified Arc<[u8]> pointer identity.
        let data = self.unify(scratch.finish_slice());
        let access_type = self.access_type(&data);
        (access_type > AccessType::Forbidden).then_some((data, access_type))
    }
}

/// Accepts every tag set unchanged.
struct AcceptAll;

impl TagValueValidator for AcceptAll {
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
struct LeafScratch {
    tags: Vec<(u32, u32)>,
    writer: BitWriter,
}

/// Decoder half of `TagValueCoder`.
///
/// Uses a flat arena (`nodes` + `leaves`) and an 8-bit LSB-first prefix lookup table for O(1)
/// decoding of common short Huffman codes without per-node heap allocations or pointer chasing.
#[derive(Debug)]
pub struct TagValueDecoder {
    root: u32,
    nodes: Vec<(u32, u32)>,
    leaves: Vec<TagValueWrapper>,
    lut: [u32; LUT_SIZE],
}

impl TagValueDecoder {
    pub fn try_from_reader(
        reader: &mut BitReader<'_>,
        validator: Option<&mut dyn TagValueValidator>,
    ) -> Result<Self> {
        let mut accept_all = AcceptAll;
        let validator = validator.unwrap_or(&mut accept_all);
        let max_bits = reader.data().len().saturating_mul(8);
        let is_branch_root = reader.bit_position() < max_bits && reader.peek_bits(1) != 0;
        let (mut nodes, mut leaves) = if is_branch_root {
            (Vec::with_capacity(64), Vec::with_capacity(64))
        } else {
            (Vec::new(), Vec::new())
        };
        let mut scratch = LeafScratch::default();
        let mut lut = [NONE_LEAF; LUT_SIZE];
        let root = Self::decode_tree(
            reader,
            validator,
            &mut scratch,
            &mut nodes,
            &mut leaves,
            &mut lut,
            0,
            0,
            max_bits,
        )?;
        if reader.bit_position() > max_bits {
            return Err(CodecError::CorruptData(
                "truncated tag-value Huffman tree".into(),
            ));
        }
        Ok(Self {
            root,
            nodes,
            leaves,
            lut,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_tree(
        reader: &mut BitReader<'_>,
        validator: &mut dyn TagValueValidator,
        scratch: &mut LeafScratch,
        nodes: &mut Vec<(u32, u32)>,
        leaves: &mut Vec<TagValueWrapper>,
        lut: &mut [u32; LUT_SIZE],
        depth: usize,
        prefix: usize,
        max_bits: usize,
    ) -> Result<u32> {
        if depth > MAX_TREE_DEPTH {
            return Err(CodecError::CorruptData(
                "tag-value Huffman tree exceeds maximum depth".into(),
            ));
        }
        if reader.bit_position() > max_bits {
            return Err(CodecError::CorruptData(
                "truncated tag-value Huffman tree".into(),
            ));
        }
        if reader.decode_bit() {
            let node_idx = nodes.len();
            if node_idx >= MAX_ARENA_ENTRIES {
                return Err(CodecError::CorruptData(
                    "tag-value Huffman tree exceeds maximum node count".into(),
                ));
            }
            nodes.push((NONE_LEAF, NONE_LEAF));
            if depth == LUT_BITS as usize {
                lut[prefix] = (node_idx as u32) | (LUT_BITS << LEN_SHIFT);
            }
            let right_prefix = if depth < LUT_BITS as usize {
                prefix | (1usize << depth)
            } else {
                0
            };
            let left = Self::decode_tree(
                reader,
                validator,
                scratch,
                nodes,
                leaves,
                lut,
                depth + 1,
                prefix,
                max_bits,
            )?;
            let right = Self::decode_tree(
                reader,
                validator,
                scratch,
                nodes,
                leaves,
                lut,
                depth + 1,
                right_prefix,
                max_bits,
            )?;
            nodes[node_idx] = (left, right);
            return Ok(node_idx as u32);
        }

        let leaf_code = Self::decode_leaf(reader, validator, scratch, leaves, max_bits)?;
        if depth > 0 && depth <= LUT_BITS as usize {
            let entry = leaf_code | ((depth as u32) << LEN_SHIFT);
            let step = 1usize << depth;
            let mut slot = prefix;
            while slot < LUT_SIZE {
                lut[slot] = entry;
                slot += step;
            }
        }
        Ok(leaf_code)
    }

    fn decode_leaf(
        reader: &mut BitReader<'_>,
        validator: &mut dyn TagValueValidator,
        scratch: &mut LeafScratch,
        leaves: &mut Vec<TagValueWrapper>,
        max_bits: usize,
    ) -> Result<u32> {
        scratch.tags.clear();
        let mut idx = 0u32;
        loop {
            if reader.bit_position() > max_bits {
                return Err(CodecError::CorruptData(
                    "truncated tag-value leaf".into(),
                ));
            }
            let delta = reader.decode_var_bits();
            if delta == 0 {
                break;
            }
            idx = idx.checked_add(delta).ok_or_else(|| {
                CodecError::CorruptData("tag-value lookup index overflow".into())
            })?;
            scratch.tags.push((idx, reader.decode_var_bits()));
        }

        let Some((data, access_type)) = validator.filter(&scratch.tags, &mut scratch.writer) else {
            return Ok(NONE_LEAF);
        };
        let leaf_idx = leaves.len();
        if leaf_idx >= MAX_ARENA_ENTRIES {
            return Err(CodecError::CorruptData(
                "tag-value Huffman tree exceeds maximum leaf count".into(),
            ));
        }
        leaves.push(TagValueWrapper {
            data,
            access_type,
            dictionary_idx: leaf_idx as u32,
        });
        Ok(LEAF_FLAG | (leaf_idx as u32))
    }

    #[inline]
    pub fn decode_tag_value_set(&self, reader: &mut BitReader<'_>) -> Option<&TagValueWrapper> {
        if self.nodes.is_empty() {
            return if self.root == NONE_LEAF {
                None
            } else {
                Some(&self.leaves[(self.root & INDEX_MASK) as usize])
            };
        }
        let peek = reader.peek_bits(LUT_BITS) as usize;
        let entry = self.lut[peek];
        let len = (entry >> LEN_SHIFT) & LEN_MASK;
        reader.consume_bits(len);
        let mut node = entry & (LEAF_FLAG | INDEX_MASK);
        while (node & LEAF_FLAG) == 0 {
            let (left, right) = self.nodes[node as usize];
            node = if reader.decode_bit() { right } else { left };
        }
        if node == NONE_LEAF {
            None
        } else {
            Some(&self.leaves[(node & INDEX_MASK) as usize])
        }
    }
}

#[derive(Debug, Clone)]
struct EncodeEntry {
    id: u32,
    frequency: u64,
    code_bits: u64,
    code_len: u8,
    /// Fallback bit path only populated if a Huffman code exceeds 64 bits.
    long_path: Option<Box<[bool]>>,
}

impl EncodeEntry {
    #[inline]
    fn new(id: u32) -> Self {
        Self {
            id,
            frequency: 0,
            code_bits: 0,
            code_len: 0,
            long_path: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HuffHeapItem {
    id: u32,
    frequency: u64,
    node_idx: u32,
}

#[derive(Debug, Clone, Copy)]
enum HuffNode {
    /// `u32::MAX` denotes the empty (`None`) tag-set entry; otherwise indexes into `leaves`.
    Leaf { leaf_idx: u32 },
    Branch { left: u32, right: u32 },
}

impl PartialEq for HuffHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.frequency == other.frequency && self.id == other.id
    }
}
impl Eq for HuffHeapItem {}

impl PartialOrd for HuffHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HuffHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap ordering: smallest frequency first, tie-break by smallest id (matching Java PriorityQueue)
        other
            .frequency
            .cmp(&self.frequency)
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// 3-pass Huffman encoder matching `TagValueCoder` write mode.
#[derive(Debug, Default)]
pub struct TagValueEncoder {
    empty_entry: Option<EncodeEntry>,
    index: HashMap<Box<[u8]>, u32, FastBuildHasher>,
    entries: Vec<EncodeEntry>,
    next_id: u32,
    pass: u8,
}

impl TagValueEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_pass(&mut self, writer: &mut BitWriter) {
        self.pass += 1;
        if self.pass == 3 {
            if self.empty_entry.is_none() && self.entries.is_empty() {
                let id = self.next_id;
                self.next_id += 1;
                self.empty_entry = Some(EncodeEntry::new(id));
            }

            let leaf_count = self.entries.len() + usize::from(self.empty_entry.is_some());
            let mut tree: Vec<HuffNode> = Vec::with_capacity(leaf_count.saturating_mul(2));
            let mut heap: BinaryHeap<HuffHeapItem> = BinaryHeap::with_capacity(leaf_count);

            if let Some(ref entry) = self.empty_entry {
                let node_idx = tree.len() as u32;
                tree.push(HuffNode::Leaf { leaf_idx: u32::MAX });
                heap.push(HuffHeapItem {
                    id: entry.id,
                    frequency: entry.frequency,
                    node_idx,
                });
            }
            for (idx, entry) in self.entries.iter().enumerate() {
                let node_idx = tree.len() as u32;
                tree.push(HuffNode::Leaf {
                    leaf_idx: idx as u32,
                });
                heap.push(HuffHeapItem {
                    id: entry.id,
                    frequency: entry.frequency,
                    node_idx,
                });
            }

            while heap.len() > 1 {
                let left = heap.pop().unwrap();
                let right = heap.pop().unwrap();
                let id = self.next_id;
                self.next_id += 1;
                let freq = left.frequency.saturating_add(right.frequency);
                let node_idx = tree.len() as u32;
                tree.push(HuffNode::Branch {
                    left: left.node_idx,
                    right: right.node_idx,
                });
                heap.push(HuffHeapItem {
                    id,
                    frequency: freq,
                    node_idx,
                });
            }

            let root = heap.pop().unwrap();
            let mut key_slices: Vec<&[u8]> = vec![&[]; self.entries.len()];
            for (k, &idx) in &self.index {
                key_slices[idx as usize] = k;
            }
            let mut path = Vec::with_capacity(32);
            Self::encode_tree(
                &tree,
                root.node_idx,
                &mut self.empty_entry,
                &key_slices,
                &mut self.entries,
                writer,
                0,
                &mut path,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_tree(
        tree: &[HuffNode],
        node_idx: u32,
        empty_entry: &mut Option<EncodeEntry>,
        key_slices: &[&[u8]],
        entries: &mut [EncodeEntry],
        writer: &mut BitWriter,
        code_bits: u64,
        path: &mut Vec<bool>,
    ) {
        match tree[node_idx as usize] {
            HuffNode::Branch { left, right } => {
                writer.encode_bit(true);
                let depth = path.len();
                path.push(false);
                Self::encode_tree(
                    tree,
                    left,
                    empty_entry,
                    key_slices,
                    entries,
                    writer,
                    code_bits,
                    path,
                );
                path.pop();
                path.push(true);
                let right_bits = if depth < 64 {
                    code_bits | (1u64 << depth)
                } else {
                    code_bits
                };
                Self::encode_tree(
                    tree,
                    right,
                    empty_entry,
                    key_slices,
                    entries,
                    writer,
                    right_bits,
                    path,
                );
                path.pop();
            }
            HuffNode::Leaf { leaf_idx } => {
                writer.encode_bit(false);
                let assign_code = |entry: &mut EncodeEntry| {
                    if path.len() <= 64 {
                        entry.code_bits = code_bits;
                        entry.code_len = path.len() as u8;
                        entry.long_path = None;
                    } else {
                        entry.code_bits = 0;
                        entry.code_len = 0;
                        entry.long_path = Some(path.as_slice().into());
                    }
                };
                if leaf_idx == u32::MAX {
                    if let Some(entry) = empty_entry.as_mut() {
                        assign_code(entry);
                    }
                    writer.encode_var_bits(0);
                } else {
                    let idx = leaf_idx as usize;
                    assign_code(&mut entries[idx]);
                    let mut src = BitReader::new(key_slices[idx]);
                    loop {
                        let delta = src.decode_var_bits();
                        writer.encode_var_bits(delta);
                        if delta == 0 {
                            break;
                        }
                        let val = src.decode_var_bits();
                        writer.encode_var_bits(val);
                    }
                }
            }
        }
    }

    #[inline]
    pub fn encode_tag_value_set(&mut self, data: Option<&[u8]>, writer: &mut BitWriter) {
        match self.pass {
            2 => match data.filter(|s| !s.is_empty()) {
                None => {
                    let entry = self.empty_entry.get_or_insert_with(|| {
                        let id = self.next_id;
                        self.next_id += 1;
                        EncodeEntry::new(id)
                    });
                    entry.frequency += 1;
                }
                Some(bytes) => {
                    if let Some(&idx) = self.index.get(bytes) {
                        self.entries[idx as usize].frequency += 1;
                    } else {
                        let id = self.next_id;
                        self.next_id += 1;
                        let idx = self.entries.len() as u32;
                        let mut entry = EncodeEntry::new(id);
                        entry.frequency = 1;
                        self.entries.push(entry);
                        self.index.insert(Box::from(bytes), idx);
                    }
                }
            },
            3 => {
                let entry = match data.filter(|s| !s.is_empty()) {
                    None => self
                        .empty_entry
                        .as_ref()
                        .expect("missing empty tag-value entry in pass 3"),
                    Some(bytes) => {
                        let idx = self.index[bytes];
                        &self.entries[idx as usize]
                    }
                };
                if let Some(long_path) = &entry.long_path {
                    for &bit in long_path {
                        writer.encode_bit(bit);
                    }
                } else {
                    writer.encode_bits_lsb(u32::from(entry.code_len), entry.code_bits);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tag_bytes(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut w = BitWriter::new();
        let mut last = 0u32;
        for &(idx, val) in pairs {
            w.encode_var_bits(idx - last);
            w.encode_var_bits(val);
            last = idx;
        }
        w.encode_var_bits(0);
        w.finish()
    }

    #[test]
    fn tag_value_coder_round_trip() {
        let t1 = make_tag_bytes(&[(1, 3), (5, 2)]);
        let t2 = make_tag_bytes(&[(2, 7)]);
        let seq: Vec<Option<&[u8]>> = vec![
            Some(&t1),
            Some(&t1),
            None,
            Some(&t2),
            Some(&t1),
            None,
        ];

        let mut enc = TagValueEncoder::new();
        let mut encoded = Vec::new();
        for pass in 1..=3 {
            let mut w = BitWriter::new();
            enc.begin_pass(&mut w);
            for &item in &seq {
                enc.encode_tag_value_set(item, &mut w);
            }
            if pass == 3 {
                encoded = w.finish();
            }
        }

        let mut r = BitReader::new(&encoded);
        let dec = TagValueDecoder::try_from_reader(&mut r, None).unwrap();
        for &expected in &seq {
            let got = dec.decode_tag_value_set(&mut r).map(|w| w.data.as_ref());
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn decode_tree_rejects_excessive_depth_without_stack_overflow() {
        let junk = vec![0xFFu8; 16 * 1024];
        let mut r = BitReader::new(&junk);
        assert!(TagValueDecoder::try_from_reader(&mut r, None).is_err());
    }

    #[test]
    fn encode_tree_handles_deep_skewed_huffman_tree() {
        // Construct 36 distinct symbols with Fibonacci-like weights to force depth >= 34
        let count = 36usize;
        let tags: Vec<Vec<u8>> = (1..=count)
            .map(|i| make_tag_bytes(&[(i as u32, 1)]))
            .collect();
        let mut enc = TagValueEncoder::new();
        let mut w_pass2 = BitWriter::new();
        enc.begin_pass(&mut w_pass2); // pass 1
        let mut w2 = BitWriter::new();
        enc.begin_pass(&mut w2); // pass 2
        // Populate frequencies directly via repeated encodes for small indices and override for skew
        for (i, t) in tags.iter().enumerate() {
            enc.encode_tag_value_set(Some(t), &mut w2);
            // Exponential weights force a completely degenerate chain of depth count - 1
            let idx = enc.index[t.as_slice()] as usize;
            enc.entries[idx].frequency = 1u64 << (i + 1);
        }
        let mut w3 = BitWriter::new();
        enc.begin_pass(&mut w3); // pass 3 — must not overflow range << 1 or underflow range - 1
        for t in &tags {
            enc.encode_tag_value_set(Some(t), &mut w3);
        }
        let encoded = w3.finish();

        let mut r = BitReader::new(&encoded);
        let dec = TagValueDecoder::try_from_reader(&mut r, None).expect("deep tree decodes");
        for t in &tags {
            let got = dec.decode_tag_value_set(&mut r).map(|w| w.data.as_ref());
            assert_eq!(got, Some(t.as_slice()));
        }
    }

    #[test]
    fn encode_and_decode_depth_64_and_over_64_fallback() {
        // Fibonacci weights force a strictly degenerate chain of depth = count - 1.
        let build_fib_tags = |count: usize| -> (Vec<Vec<u8>>, Vec<u8>) {
            let tags: Vec<Vec<u8>> = (1..=count)
                .map(|i| make_tag_bytes(&[(i as u32, 1)]))
                .collect();
            let mut enc = TagValueEncoder::new();
            let mut w1 = BitWriter::new();
            enc.begin_pass(&mut w1);
            let mut w2 = BitWriter::new();
            enc.begin_pass(&mut w2);
            let (mut a, mut b) = (1u64, 1u64);
            for t in &tags {
                enc.encode_tag_value_set(Some(t), &mut w2);
                let idx = enc.index[t.as_slice()] as usize;
                enc.entries[idx].frequency = a;
                let next = a.saturating_add(b);
                a = b;
                b = next;
            }
            let mut w3 = BitWriter::new();
            enc.begin_pass(&mut w3);
            for t in &tags {
                enc.encode_tag_value_set(Some(t), &mut w3);
            }
            (tags, w3.finish())
        };

        // Depth 64 (count = 65): fits in packed u64 path and decodes cleanly at MAX_TREE_DEPTH.
        let (tags64, enc64) = build_fib_tags(65);
        let mut r64 = BitReader::new(&enc64);
        let dec64 = TagValueDecoder::try_from_reader(&mut r64, None).expect("depth 64 decodes");
        for t in &tags64 {
            let got = dec64.decode_tag_value_set(&mut r64).map(|w| w.data.as_ref());
            assert_eq!(got, Some(t.as_slice()));
        }

        // Depth 69 (count = 70): exercises encoder long_path fallback (> 64 bits) without panic,
        // and decoder cleanly rejects depth > MAX_TREE_DEPTH.
        let (tags70, enc70) = build_fib_tags(70);
        let mut r70 = BitReader::new(&enc70);
        assert!(TagValueDecoder::try_from_reader(&mut r70, None).is_err());
        assert!(!tags70.is_empty());
    }

    #[test]
    fn single_leaf_and_empty_slice_round_trip() {
        // Single None/empty-slice symbol -> 0-bit codes, single-leaf fast path
        let mut enc = TagValueEncoder::new();
        let mut encoded = Vec::new();
        for pass in 1..=3 {
            let mut w = BitWriter::new();
            enc.begin_pass(&mut w);
            enc.encode_tag_value_set(None, &mut w);
            enc.encode_tag_value_set(Some(&[]), &mut w);
            if pass == 3 {
                encoded = w.finish();
            }
        }
        let mut r = BitReader::new(&encoded);
        let dec = TagValueDecoder::try_from_reader(&mut r, None).unwrap();
        let pos0 = r.bit_position();
        assert!(dec.decode_tag_value_set(&mut r).is_none());
        assert!(dec.decode_tag_value_set(&mut r).is_none());
        assert_eq!(r.bit_position(), pos0, "single-leaf must consume 0 bits");

        // Single non-empty symbol -> 0-bit code returning Some
        let t1 = make_tag_bytes(&[(3, 9)]);
        let mut enc2 = TagValueEncoder::new();
        let mut encoded2 = Vec::new();
        for pass in 1..=3 {
            let mut w = BitWriter::new();
            enc2.begin_pass(&mut w);
            enc2.encode_tag_value_set(Some(&t1), &mut w);
            enc2.encode_tag_value_set(Some(&t1), &mut w);
            if pass == 3 {
                encoded2 = w.finish();
            }
        }
        let mut r2 = BitReader::new(&encoded2);
        let dec2 = TagValueDecoder::try_from_reader(&mut r2, None).unwrap();
        let pos2 = r2.bit_position();
        assert_eq!(
            dec2.decode_tag_value_set(&mut r2).map(|w| w.data.as_ref()),
            Some(t1.as_slice())
        );
        assert_eq!(r2.bit_position(), pos2, "single-leaf must consume 0 bits");
    }

    #[test]
    fn decode_tree_rejects_truncated_rightmost_leaf() {
        // Branch (1), left empty leaf (0, var_bits(0) = 1), right leaf bit (0) with missing terminator.
        // Total 1 byte: bits 0..3 = [1, 0, 1, 0], remaining 4 bits = 0 (no 1-bit for delta=0 var_bits!).
        let truncated = [0b0000_0101u8];
        let mut r = BitReader::new(&truncated);
        assert!(TagValueDecoder::try_from_reader(&mut r, None).is_err());
    }
}

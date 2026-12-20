//! Huffman-coded OSM tag-set dictionary matching `btools.codec.TagValueCoder`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use brouter_util::{BitReader, BitWriter};

use crate::error::{CodecError, Result};

const MAX_TREE_DEPTH: usize = 64;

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
}

/// Profile-driven validator/filter used while decoding `.rd5` way tag dictionaries.
pub trait TagValueValidator {
    fn access_type(&mut self, tag_value_set: &[u8]) -> AccessType;
    fn unify(&mut self, tag_value_set: &[u8]) -> Arc<[u8]>;
    fn is_lookup_idx_used(&self, idx: usize) -> bool;
    fn check_start_way(&mut self, tag_value_set: &[u8]) -> bool;
}

#[derive(Debug)]
enum DecodeNode {
    Branch(Box<DecodeNode>, Box<DecodeNode>),
    Leaf(Option<TagValueWrapper>),
}

/// Decoder half of `TagValueCoder`.
#[derive(Debug)]
pub struct TagValueDecoder {
    root: DecodeNode,
}

impl TagValueDecoder {
    pub fn from_reader(
        reader: &mut BitReader<'_>,
        validator: Option<&mut dyn TagValueValidator>,
    ) -> Self {
        Self::try_from_reader(reader, validator).unwrap_or(Self {
            root: DecodeNode::Leaf(None),
        })
    }

    pub fn try_from_reader(
        reader: &mut BitReader<'_>,
        mut validator: Option<&mut dyn TagValueValidator>,
    ) -> Result<Self> {
        let max_bits = reader.data().len().saturating_mul(8);
        let root = Self::decode_tree(reader, &mut validator, 0, max_bits)?;
        Ok(Self { root })
    }

    fn decode_tree(
        reader: &mut BitReader<'_>,
        validator: &mut Option<&mut dyn TagValueValidator>,
        depth: usize,
        max_bits: usize,
    ) -> Result<DecodeNode> {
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
            let left = Self::decode_tree(reader, validator, depth + 1, max_bits)?;
            let right = Self::decode_tree(reader, validator, depth + 1, max_bits)?;
            return Ok(DecodeNode::Branch(Box::new(left), Box::new(right)));
        }

        let mut writer = BitWriter::with_capacity(64);
        let mut inum: usize = 0;
        let mut last_encoded_inum: usize = 0;
        let mut has_data = false;

        loop {
            if reader.bit_position() > max_bits {
                return Err(CodecError::CorruptData(
                    "truncated tag-value leaf".into(),
                ));
            }
            let delta = reader.decode_var_bits() as usize;
            if delta == 0 {
                if !has_data {
                    return Ok(DecodeNode::Leaf(None));
                }
                writer.encode_var_bits(0);
                break;
            }
            inum = inum.checked_add(delta).ok_or_else(|| {
                CodecError::CorruptData("tag-value lookup index overflow".into())
            })?;
            let data = reader.decode_var_bits();

            let used = match validator.as_deref() {
                Some(v) => v.is_lookup_idx_used(inum),
                None => true,
            };
            if used {
                let enc_delta = u32::try_from(inum - last_encoded_inum).map_err(|_| {
                    CodecError::CorruptData("tag-value encoded delta overflow".into())
                })?;
                has_data = true;
                writer.encode_var_bits(enc_delta);
                writer.encode_var_bits(data);
                last_encoded_inum = inum;
            }
        }

        let bytes = writer.finish();
        let (unified, access_type) = match validator.as_deref_mut() {
            Some(v) => {
                let u = v.unify(&bytes);
                let at = v.access_type(&u);
                (u, at)
            }
            None => (Arc::from(bytes.into_boxed_slice()), AccessType::Normal),
        };

        if access_type > AccessType::Forbidden {
            Ok(DecodeNode::Leaf(Some(TagValueWrapper {
                data: unified,
                access_type,
            })))
        } else {
            Ok(DecodeNode::Leaf(None))
        }
    }

    #[inline]
    pub fn decode_tag_value_set(&self, reader: &mut BitReader<'_>) -> Option<&TagValueWrapper> {
        let mut node = &self.root;
        while let DecodeNode::Branch(left, right) = node {
            node = if reader.decode_bit() { right } else { left };
        }
        match node {
            DecodeNode::Leaf(w) => w.as_ref(),
            DecodeNode::Branch(..) => unreachable!(),
        }
    }
}

#[derive(Debug, Clone)]
struct EncodeEntry {
    id: u32,
    data: Option<Vec<u8>>,
    frequency: u64,
    path: Vec<bool>,
}

#[derive(Debug)]
struct HuffNode {
    id: u32,
    frequency: u64,
    kind: HuffKind,
}

#[derive(Debug)]
enum HuffKind {
    Leaf { key: Option<Vec<u8>> },
    Branch { left: Box<HuffNode>, right: Box<HuffNode> },
}

impl PartialEq for HuffNode {
    fn eq(&self, other: &Self) -> bool {
        self.frequency == other.frequency && self.id == other.id
    }
}
impl Eq for HuffNode {}

impl PartialOrd for HuffNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HuffNode {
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
    entries: HashMap<Option<Vec<u8>>, EncodeEntry>,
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
            if self.entries.is_empty() {
                let id = self.next_id;
                self.next_id += 1;
                self.entries.insert(
                    None,
                    EncodeEntry {
                        id,
                        data: None,
                        frequency: 0,
                        path: Vec::new(),
                    },
                );
            }

            let mut heap = BinaryHeap::with_capacity(self.entries.len() * 2);
            for entry in self.entries.values() {
                heap.push(HuffNode {
                    id: entry.id,
                    frequency: entry.frequency,
                    kind: HuffKind::Leaf {
                        key: entry.data.clone(),
                    },
                });
            }

            while heap.len() > 1 {
                let left = heap.pop().unwrap();
                let right = heap.pop().unwrap();
                let id = self.next_id;
                self.next_id += 1;
                let freq = left.frequency.saturating_add(right.frequency);
                heap.push(HuffNode {
                    id,
                    frequency: freq,
                    kind: HuffKind::Branch {
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                });
            }

            let root = heap.pop().unwrap();
            let mut path = Vec::new();
            self.encode_tree(&root, writer, &mut path);
        }
    }

    fn encode_tree(&mut self, node: &HuffNode, writer: &mut BitWriter, path: &mut Vec<bool>) {
        match &node.kind {
            HuffKind::Branch { left, right } => {
                writer.encode_bit(true);
                path.push(false);
                self.encode_tree(left, writer, path);
                path.pop();
                path.push(true);
                self.encode_tree(right, writer, path);
                path.pop();
            }
            HuffKind::Leaf { key } => {
                writer.encode_bit(false);
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.path.clear();
                    entry.path.extend_from_slice(path);
                }
                match key {
                    None => writer.encode_var_bits(0),
                    Some(bytes) => {
                        let mut src = BitReader::new(bytes);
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
    }

    pub fn encode_tag_value_set(&mut self, data: Option<&[u8]>, writer: &mut BitWriter) {
        let key = data.filter(|s| !s.is_empty()).map(<[u8]>::to_vec);
        match self.pass {
            2 => {
                let next_id = &mut self.next_id;
                let entry = self.entries.entry(key.clone()).or_insert_with(|| {
                    let id = *next_id;
                    *next_id += 1;
                    EncodeEntry {
                        id,
                        data: key,
                        frequency: 0,
                        path: Vec::new(),
                    }
                });
                entry.frequency += 1;
            }
            3 => {
                let entry = &self.entries[&key];
                for &bit in &entry.path {
                    writer.encode_bit(bit);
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
        let dec = TagValueDecoder::from_reader(&mut r, None);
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
            let key = Some(t.clone());
            // Exponential weights force a completely degenerate chain of depth count - 1
            enc.entries.get_mut(&key).unwrap().frequency = 1u64 << (i + 1);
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
}

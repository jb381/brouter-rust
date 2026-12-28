//! Pure-Rust OSM `.pbf` protobuf reader using `prost` + `flate2`.
//!
//! Supports zero-copy borrowed tags, reusable protobuf/zlib buffers, fast-path `DenseNodes`
//! integer coordinate scaling, and multi-core pipelined two-pass ingestion.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};

use brouter_util::RawCoord;
use flate2::{Decompress, FlushDecompress, Status};
use prost::Message;

use crate::error::{MapCreatorError, Result};

const PBF_BUF_READER_CAPACITY: usize = 2 * 1024 * 1024;
const MAX_RAW_BLOB_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Message)]
struct BlobHeader {
    #[prost(string, tag = "1")]
    r#type: String,
    #[prost(bytes = "vec", optional, tag = "2")]
    indexdata: Option<Vec<u8>>,
    #[prost(int32, tag = "3")]
    datasize: i32,
}

#[derive(Clone, PartialEq, Message)]
struct Blob {
    #[prost(bytes = "vec", optional, tag = "1")]
    raw: Option<Vec<u8>>,
    #[prost(int32, optional, tag = "2")]
    raw_size: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "3")]
    zlib_data: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
struct HeaderBlock {
    #[prost(string, repeated, tag = "4")]
    required_features: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct StringTable {
    #[prost(bytes = "vec", repeated, tag = "1")]
    s: Vec<Vec<u8>>,
}

/// Empty marker message used to detect presence of skipped primitive sub-messages without
/// allocating or decoding their inner repeated fields.
#[derive(Clone, PartialEq, Message)]
struct SkipMessage {}

#[derive(Clone, PartialEq, Message)]
struct PrimitiveBlock {
    #[prost(message, required, tag = "1")]
    stringtable: StringTable,
    #[prost(message, repeated, tag = "2")]
    primitivegroup: Vec<PrimitiveGroup>,
    #[prost(int32, optional, tag = "17", default = "100")]
    granularity: Option<i32>,
    #[prost(int64, optional, tag = "19", default = "0")]
    lat_offset: Option<i64>,
    #[prost(int64, optional, tag = "20", default = "0")]
    lon_offset: Option<i64>,
}

#[derive(Clone, PartialEq, Message)]
struct PrimitiveGroup {
    #[prost(message, repeated, tag = "1")]
    nodes: Vec<PbfNode>,
    #[prost(message, optional, tag = "2")]
    dense: Option<DenseNodes>,
    #[prost(message, repeated, tag = "3")]
    ways: Vec<PbfWay>,
    #[prost(message, repeated, tag = "4")]
    relations: Vec<PbfRelation>,
}

/// Pass-1 block: decodes ways & relations while skipping `PbfNode`/`DenseNodes` payloads
/// (recording only whether node primitives exist so Pass 2 knows which blobs to revisit).
#[derive(Clone, PartialEq, Message)]
struct Pass1PrimitiveBlock {
    #[prost(message, required, tag = "1")]
    stringtable: StringTable,
    #[prost(message, repeated, tag = "2")]
    primitivegroup: Vec<Pass1PrimitiveGroup>,
    #[prost(int32, optional, tag = "17", default = "100")]
    granularity: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
struct Pass1PrimitiveGroup {
    #[prost(message, repeated, tag = "1")]
    nodes: Vec<SkipMessage>,
    #[prost(message, optional, tag = "2")]
    dense: Option<SkipMessage>,
    #[prost(message, repeated, tag = "3")]
    ways: Vec<PbfWay>,
    #[prost(message, repeated, tag = "4")]
    relations: Vec<PbfRelation>,
}

/// Pass-2 block: decodes only nodes & dense nodes while skipping ways & relations.
#[derive(Clone, PartialEq, Message)]
struct Pass2PrimitiveBlock {
    #[prost(message, required, tag = "1")]
    stringtable: StringTable,
    #[prost(message, repeated, tag = "2")]
    primitivegroup: Vec<Pass2PrimitiveGroup>,
    #[prost(int32, optional, tag = "17", default = "100")]
    granularity: Option<i32>,
    #[prost(int64, optional, tag = "19", default = "0")]
    lat_offset: Option<i64>,
    #[prost(int64, optional, tag = "20", default = "0")]
    lon_offset: Option<i64>,
}

#[derive(Clone, PartialEq, Message)]
struct Pass2PrimitiveGroup {
    #[prost(message, repeated, tag = "1")]
    nodes: Vec<PbfNode>,
    #[prost(message, optional, tag = "2")]
    dense: Option<DenseNodes>,
}

#[derive(Clone, PartialEq, Message)]
struct PbfNode {
    #[prost(sint64, tag = "1")]
    id: i64,
    #[prost(uint32, repeated, tag = "2")]
    keys: Vec<u32>,
    #[prost(uint32, repeated, tag = "3")]
    vals: Vec<u32>,
    #[prost(sint64, tag = "8")]
    lat: i64,
    #[prost(sint64, tag = "9")]
    lon: i64,
}

#[derive(Clone, PartialEq, Message)]
struct DenseNodes {
    #[prost(sint64, repeated, tag = "1")]
    id: Vec<i64>,
    #[prost(sint64, repeated, tag = "8")]
    lat: Vec<i64>,
    #[prost(sint64, repeated, tag = "9")]
    lon: Vec<i64>,
    #[prost(int32, repeated, tag = "10")]
    keys_vals: Vec<i32>,
}

#[derive(Clone, PartialEq, Message)]
struct PbfWay {
    #[prost(int64, tag = "1")]
    id: i64,
    #[prost(uint32, repeated, tag = "2")]
    keys: Vec<u32>,
    #[prost(uint32, repeated, tag = "3")]
    vals: Vec<u32>,
    #[prost(sint64, repeated, tag = "8")]
    refs: Vec<i64>,
}

#[derive(Clone, PartialEq, Message)]
struct PbfRelation {
    #[prost(int64, tag = "1")]
    id: i64,
    #[prost(uint32, repeated, tag = "2")]
    keys: Vec<u32>,
    #[prost(uint32, repeated, tag = "3")]
    vals: Vec<u32>,
    #[prost(int32, repeated, tag = "8")]
    roles_sid: Vec<i32>,
    #[prost(sint64, repeated, tag = "9")]
    memids: Vec<i64>,
    #[prost(int32, repeated, tag = "10")]
    types: Vec<i32>,
}

/// Decoded OSM relation members relevant to BRouter (route ways + turn restriction members).
#[derive(Debug, Clone)]
pub struct ParsedRelation<'a> {
    pub id: i64,
    pub tags: &'a [(&'a str, &'a str)],
    pub way_ids: &'a [i64],
    pub from_wids: &'a [i64],
    pub to_wids: &'a [i64],
    pub via_nids: &'a [i64],
}

/// Visitor trait invoked while streaming an OSM `.pbf` file.
pub trait PbfVisitor {
    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()>;
    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(&str, &str)]) -> Result<()>;
    fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()>;
}

/// Pass-1 visitor for two-pass PBF ingestion (ways + relations only).
pub(crate) trait PbfPass1Visitor {
    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(&str, &str)]) -> Result<()>;
    fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()>;
}

/// Pass-2 visitor for two-pass PBF ingestion (filtered nodes only).
pub(crate) trait PbfPass2Visitor {
    fn want_node(&self, id: i64) -> bool;
    fn on_skipped_node(&mut self);
    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()>;
}

/// Streams an OSM `.pbf` file from disk, invoking `visitor` for every node, way, and relation.
pub fn parse_pbf_file(path: &Path, visitor: &mut impl PbfVisitor) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(PBF_BUF_READER_CAPACITY, file);
    parse_pbf_reader(&mut reader, visitor)
}

/// Streams an OSM `.pbf` byte stream, invoking `visitor` for every primitive.
pub fn parse_pbf_reader<R: Read>(reader: &mut R, visitor: &mut impl PbfVisitor) -> Result<()> {
    let mut len_buf = [0u8; 4];
    let mut header_buf = Vec::new();
    let mut blob_buf = Vec::new();
    let mut raw_buf = Vec::new();
    let mut decompressor = Decompress::new(true);

    let mut bh = BlobHeader::default();
    let mut blob = Blob::default();
    let mut hb = HeaderBlock::default();
    let mut block = PrimitiveBlock::default();

    let mut refs_buf: Vec<i64> = Vec::with_capacity(64);
    let mut way_ids_buf: Vec<i64> = Vec::with_capacity(32);
    let mut from_buf: Vec<i64> = Vec::with_capacity(4);
    let mut to_buf: Vec<i64> = Vec::with_capacity(4);
    let mut via_buf: Vec<i64> = Vec::with_capacity(4);

    loop {
        if read_len_or_eof(reader, &mut len_buf)?.is_none() {
            break;
        }
        let header_size = u32::from_be_bytes(len_buf) as usize;
        if header_size > 64 * 1024 {
            return Err(MapCreatorError::Pbf(format!(
                "BlobHeader too large: {header_size}"
            )));
        }
        header_buf.resize(header_size, 0);
        reader.read_exact(&mut header_buf)?;
        bh.clear();
        bh.merge(header_buf.as_slice())
            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;

        if bh.datasize < 0 || bh.datasize > 64 * 1024 * 1024 {
            return Err(MapCreatorError::Pbf(format!(
                "invalid Blob datasize: {}",
                bh.datasize
            )));
        }
        blob_buf.resize(bh.datasize as usize, 0);
        reader.read_exact(&mut blob_buf)?;

        if bh.r#type == "OSMHeader" {
            validate_osm_header(
                &blob_buf,
                &mut blob,
                &mut hb,
                &mut decompressor,
                &mut raw_buf,
            )?;
            continue;
        }
        if bh.r#type != "OSMData" {
            continue;
        }

        blob.clear();
        blob.merge(blob_buf.as_slice())
            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
        let payload = decompress_blob(&blob, &mut decompressor, &mut raw_buf)?;

        block.clear();
        block
            .merge(payload)
            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;

        let granularity = i64::from(block.granularity.unwrap_or(100));
        if granularity <= 0 {
            return Err(MapCreatorError::Pbf(format!(
                "invalid PrimitiveBlock granularity: {granularity}"
            )));
        }
        let lat_offset = block.lat_offset.unwrap_or(0);
        let lon_offset = block.lon_offset.unwrap_or(0);
        let strings = decode_string_table(&block.stringtable);
        let mut tag_buf: Vec<(&str, &str)> = Vec::with_capacity(32);

        for group in &block.primitivegroup {
            // Standard Nodes
            let mut adapter = AllNodesAdapter(visitor);
            visit_nodes(
                &group.nodes,
                &strings,
                granularity,
                lat_offset,
                lon_offset,
                &mut tag_buf,
                &mut adapter,
            )?;

            // DenseNodes
            if let Some(dense) = &group.dense {
                visit_dense_nodes(
                    dense,
                    &strings,
                    granularity,
                    lat_offset,
                    lon_offset,
                    &mut tag_buf,
                    &mut adapter,
                )?;
            }

            // Ways
            visit_ways(
                &group.ways,
                &strings,
                &mut tag_buf,
                &mut refs_buf,
                |id, refs, tags| visitor.on_way(id, refs, tags),
            )?;

            // Relations
            visit_relations(
                &group.relations,
                &strings,
                &mut tag_buf,
                &mut way_ids_buf,
                &mut from_buf,
                &mut to_buf,
                &mut via_buf,
                |rel| visitor.on_relation(rel),
            )?;
        }
    }

    Ok(())
}

struct AllNodesAdapter<'a, V>(&'a mut V);

impl<V: PbfVisitor> PbfPass2Visitor for AllNodesAdapter<'_, V> {
    #[inline]
    fn want_node(&self, _id: i64) -> bool {
        true
    }
    #[inline]
    fn on_skipped_node(&mut self) {}
    #[inline]
    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()> {
        self.0.on_node(id, coord, tags)
    }
}

/// Recorded locations (or buffered compressed payloads for non-seekable streams) of `OSMData` blobs
/// that contained nodes/dense nodes during Pass 1.
pub(crate) enum NodeBlobIndex {
    SeekOffsets(Vec<(u64, usize)>),
    Buffered(Vec<Vec<u8>>),
}

/// Runs Pass 1 of two-pass pipelined parallel PBF ingestion on `path` (ways + relations only),
/// returning a [`NodeBlobIndex`] for Pass 2. Handles both seekable files and non-seekable streams.
pub(crate) fn parse_pbf_file_pass1(
    path: &Path,
    threads: usize,
    pass1_visitor: &mut impl PbfPass1Visitor,
) -> Result<NodeBlobIndex> {
    let mut file = File::open(path)?;
    let seekable = file.seek(SeekFrom::Start(0)).is_ok();
    let workers = threads.max(1);
    let mut reader = BufReader::with_capacity(PBF_BUF_READER_CAPACITY, file);
    run_pass1(&mut reader, seekable, workers, pass1_visitor)
}

/// Runs Pass 2 of two-pass pipelined parallel PBF ingestion on `path` (filtered nodes only)
/// using the [`NodeBlobIndex`] recorded during Pass 1.
pub(crate) fn parse_pbf_file_pass2(
    path: &Path,
    node_index: NodeBlobIndex,
    threads: usize,
    pass2_visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    let workers = threads.max(1);
    match node_index {
        NodeBlobIndex::SeekOffsets(offsets) => {
            if !offsets.is_empty() {
                let file = File::open(path)?;
                run_pass2_seekable(file, &offsets, workers, pass2_visitor)?;
            }
        }
        NodeBlobIndex::Buffered(blobs) => {
            if !blobs.is_empty() {
                run_pass2_buffered(blobs, workers, pass2_visitor)?;
            }
        }
    }
    Ok(())
}

/// Two-pass helper over any non-seekable `Read` stream (used for testing non-seekable fallback).
#[cfg(test)]
pub(crate) fn parse_pbf_reader_pass1<R: Read + Send>(
    reader: &mut R,
    threads: usize,
    pass1_visitor: &mut impl PbfPass1Visitor,
) -> Result<NodeBlobIndex> {
    run_pass1(reader, false, threads.max(1), pass1_visitor)
}

#[cfg(test)]
pub(crate) fn parse_pbf_buffered_pass2(
    node_index: NodeBlobIndex,
    threads: usize,
    pass2_visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    if let NodeBlobIndex::Buffered(blobs) = node_index
        && !blobs.is_empty()
    {
        run_pass2_buffered(blobs, threads.max(1), pass2_visitor)?;
    }
    Ok(())
}

struct Pass1Slot {
    seq: usize,
    blob_offset: u64,
    blob_len: usize,
    blob_buf: Vec<u8>,
    raw_buf: Vec<u8>,
    blob: Blob,
    block: Pass1PrimitiveBlock,
    has_nodes: bool,
    has_ways_or_rels: bool,
}

impl Pass1Slot {
    fn new() -> Self {
        Self {
            seq: 0,
            blob_offset: 0,
            blob_len: 0,
            blob_buf: Vec::new(),
            raw_buf: Vec::new(),
            blob: Blob::default(),
            block: Pass1PrimitiveBlock::default(),
            has_nodes: false,
            has_ways_or_rels: false,
        }
    }
}

fn decode_pass1_slot(slot: &mut Pass1Slot, decompressor: &mut Decompress) -> Result<()> {
    slot.blob.clear();
    slot.blob
        .merge(slot.blob_buf.as_slice())
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    let payload = decompress_blob(&slot.blob, decompressor, &mut slot.raw_buf)?;
    slot.block.clear();
    slot.block
        .merge(payload)
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    let granularity = i64::from(slot.block.granularity.unwrap_or(100));
    if granularity <= 0 {
        return Err(MapCreatorError::Pbf(format!(
            "invalid PrimitiveBlock granularity: {granularity}"
        )));
    }
    slot.has_nodes = slot
        .block
        .primitivegroup
        .iter()
        .any(|g| !g.nodes.is_empty() || g.dense.is_some());
    slot.has_ways_or_rels = slot
        .block
        .primitivegroup
        .iter()
        .any(|g| !g.ways.is_empty() || !g.relations.is_empty());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn consume_pass1_slot(
    slot: &mut Pass1Slot,
    seekable: bool,
    seek_offsets: &mut Vec<(u64, usize)>,
    buffered_blobs: &mut Vec<Vec<u8>>,
    refs_buf: &mut Vec<i64>,
    way_ids_buf: &mut Vec<i64>,
    from_buf: &mut Vec<i64>,
    to_buf: &mut Vec<i64>,
    via_buf: &mut Vec<i64>,
    visitor: &mut impl PbfPass1Visitor,
) -> Result<()> {
    if slot.has_nodes {
        if seekable {
            seek_offsets.push((slot.blob_offset, slot.blob_len));
        } else {
            buffered_blobs.push(slot.blob_buf.clone());
        }
    }
    if slot.has_ways_or_rels {
        let strings = decode_string_table(&slot.block.stringtable);
        let mut tag_buf: Vec<(&str, &str)> = Vec::with_capacity(32);
        for group in &slot.block.primitivegroup {
            visit_ways(
                &group.ways,
                &strings,
                &mut tag_buf,
                refs_buf,
                |id, refs, tags| visitor.on_way(id, refs, tags),
            )?;
            visit_relations(
                &group.relations,
                &strings,
                &mut tag_buf,
                way_ids_buf,
                from_buf,
                to_buf,
                via_buf,
                |rel| visitor.on_relation(rel),
            )?;
        }
    }
    Ok(())
}

fn run_pass1<R: Read + Send>(
    reader: &mut R,
    seekable: bool,
    workers: usize,
    visitor: &mut impl PbfPass1Visitor,
) -> Result<NodeBlobIndex> {
    let mut seek_offsets = Vec::new();
    let mut buffered_blobs = Vec::new();
    let mut refs_buf: Vec<i64> = Vec::with_capacity(64);
    let mut way_ids_buf: Vec<i64> = Vec::with_capacity(32);
    let mut from_buf: Vec<i64> = Vec::with_capacity(4);
    let mut to_buf: Vec<i64> = Vec::with_capacity(4);
    let mut via_buf: Vec<i64> = Vec::with_capacity(4);

    if workers <= 1 {
        let mut len_buf = [0u8; 4];
        let mut header_buf = Vec::new();
        let mut bh = BlobHeader::default();
        let mut hb = HeaderBlock::default();
        let mut decompressor = Decompress::new(true);
        let mut slot = Pass1Slot::new();
        let mut pos = 0u64;

        loop {
            if read_len_or_eof(reader, &mut len_buf)?.is_none() {
                break;
            }
            pos += 4;
            let header_size = u32::from_be_bytes(len_buf) as usize;
            if header_size > 64 * 1024 {
                return Err(MapCreatorError::Pbf(format!(
                    "BlobHeader too large: {header_size}"
                )));
            }
            header_buf.resize(header_size, 0);
            reader.read_exact(&mut header_buf)?;
            pos += header_size as u64;
            bh.clear();
            bh.merge(header_buf.as_slice())
                .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
            if bh.datasize < 0 || bh.datasize > 64 * 1024 * 1024 {
                return Err(MapCreatorError::Pbf(format!(
                    "invalid Blob datasize: {}",
                    bh.datasize
                )));
            }
            let data_len = bh.datasize as usize;
            slot.blob_offset = pos;
            slot.blob_len = data_len;
            slot.blob_buf.resize(data_len, 0);
            reader.read_exact(&mut slot.blob_buf)?;
            pos += data_len as u64;

            if bh.r#type == "OSMHeader" {
                validate_osm_header(
                    &slot.blob_buf,
                    &mut slot.blob,
                    &mut hb,
                    &mut decompressor,
                    &mut slot.raw_buf,
                )?;
                continue;
            }
            if bh.r#type != "OSMData" {
                continue;
            }

            decode_pass1_slot(&mut slot, &mut decompressor)?;
            consume_pass1_slot(
                &mut slot,
                seekable,
                &mut seek_offsets,
                &mut buffered_blobs,
                &mut refs_buf,
                &mut way_ids_buf,
                &mut from_buf,
                &mut to_buf,
                &mut via_buf,
                visitor,
            )?;
        }

        return Ok(if seekable {
            NodeBlobIndex::SeekOffsets(seek_offsets)
        } else {
            NodeBlobIndex::Buffered(buffered_blobs)
        });
    }

    // Multi-core pipelined reader -> worker pool -> deterministic ordered collector.
    // Memory is strictly bounded by `pool_size` recycled slots; result & recycle channels
    // are unbounded so workers/collector can never deadlock on out-of-order completion.
    let pool_size = workers + 1;
    let cancel = AtomicBool::new(false);
    let (recycle_tx, recycle_rx) = mpsc::channel::<Pass1Slot>();
    let (work_tx, work_rx) = mpsc::channel::<Pass1Slot>();
    let (result_tx, result_rx) = mpsc::channel::<(usize, Result<Pass1Slot>)>();

    for _ in 0..pool_size {
        let _ = recycle_tx.send(Pass1Slot::new());
    }

    let work_rx = Mutex::new(work_rx);
    let mut final_res: Result<()> = Ok(());

    std::thread::scope(|s| {
        let reader_result_tx = result_tx.clone();
        let cancel_ref = &cancel;
        s.spawn(move || {
            let mut len_buf = [0u8; 4];
            let mut header_buf = Vec::new();
            let mut bh = BlobHeader::default();
            let mut hdr_blob = Blob::default();
            let mut hb = HeaderBlock::default();
            let mut hdr_raw = Vec::new();
            let mut hdr_dec = Decompress::new(true);
            let mut pos = 0u64;
            let mut seq = 0usize;

            loop {
                if cancel_ref.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut slot) = recycle_rx.recv() else {
                    break;
                };
                if cancel_ref.load(Ordering::Relaxed) {
                    break;
                }

                // Read until next OSMData blob or EOF
                let next_blob_res: Result<Option<()>> = (|| {
                    loop {
                        if read_len_or_eof(reader, &mut len_buf)?.is_none() {
                            return Ok(None);
                        }
                        pos += 4;
                        let header_size = u32::from_be_bytes(len_buf) as usize;
                        if header_size > 64 * 1024 {
                            return Err(MapCreatorError::Pbf(format!(
                                "BlobHeader too large: {header_size}"
                            )));
                        }
                        header_buf.resize(header_size, 0);
                        reader.read_exact(&mut header_buf)?;
                        pos += header_size as u64;
                        bh.clear();
                        bh.merge(header_buf.as_slice())
                            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
                        if bh.datasize < 0 || bh.datasize > 64 * 1024 * 1024 {
                            return Err(MapCreatorError::Pbf(format!(
                                "invalid Blob datasize: {}",
                                bh.datasize
                            )));
                        }
                        let data_len = bh.datasize as usize;
                        slot.blob_offset = pos;
                        slot.blob_len = data_len;
                        slot.blob_buf.resize(data_len, 0);
                        reader.read_exact(&mut slot.blob_buf)?;
                        pos += data_len as u64;

                        if bh.r#type == "OSMHeader" {
                            validate_osm_header(
                                &slot.blob_buf,
                                &mut hdr_blob,
                                &mut hb,
                                &mut hdr_dec,
                                &mut hdr_raw,
                            )?;
                            continue;
                        }
                        if bh.r#type != "OSMData" {
                            continue;
                        }
                        return Ok(Some(()));
                    }
                })();

                match next_blob_res {
                    Ok(Some(())) => {
                        slot.seq = seq;
                        seq += 1;
                        if work_tx.send(slot).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = reader_result_tx.send((seq, Err(e)));
                        break;
                    }
                }
            }
            drop(work_tx);
            drop(reader_result_tx);
        });

        for _ in 0..workers {
            let worker_result_tx = result_tx.clone();
            let work_rx_ref = &work_rx;
            let cancel_ref = &cancel;
            s.spawn(move || {
                let mut decompressor = Decompress::new(true);
                loop {
                    let slot_opt = match work_rx_ref.lock() {
                        Ok(guard) => guard.recv().ok(),
                        Err(_) => None,
                    };
                    let Some(mut slot) = slot_opt else {
                        break;
                    };
                    if cancel_ref.load(Ordering::Relaxed) {
                        continue;
                    }
                    let seq = slot.seq;
                    let res = decode_pass1_slot(&mut slot, &mut decompressor).map(|()| slot);
                    if worker_result_tx.send((seq, res)).is_err() {
                        break;
                    }
                }
                drop(worker_result_tx);
            });
        }
        drop(result_tx);

        // Collector on main thread: reorders by `seq` and invokes `visitor` deterministically.
        let mut recycle_tx = Some(recycle_tx);
        let mut pending: BTreeMap<usize, Result<Pass1Slot>> = BTreeMap::new();
        let mut next_seq = 0usize;

        while let Ok((seq, res)) = result_rx.recv() {
            pending.insert(seq, res);
            while let Some(item) = pending.remove(&next_seq) {
                next_seq += 1;
                match item {
                    Ok(mut slot) => {
                        if let Err(e) = consume_pass1_slot(
                            &mut slot,
                            seekable,
                            &mut seek_offsets,
                            &mut buffered_blobs,
                            &mut refs_buf,
                            &mut way_ids_buf,
                            &mut from_buf,
                            &mut to_buf,
                            &mut via_buf,
                            visitor,
                        ) {
                            final_res = Err(e);
                            cancel.store(true, Ordering::Relaxed);
                            recycle_tx = None;
                            break;
                        }
                        if let Some(tx) = &recycle_tx {
                            let _ = tx.send(slot);
                        }
                    }
                    Err(e) => {
                        final_res = Err(e);
                        cancel.store(true, Ordering::Relaxed);
                        recycle_tx = None;
                        break;
                    }
                }
            }
            if final_res.is_err() {
                break;
            }
        }
        drop(recycle_tx);
    });

    final_res?;
    Ok(if seekable {
        NodeBlobIndex::SeekOffsets(seek_offsets)
    } else {
        NodeBlobIndex::Buffered(buffered_blobs)
    })
}

struct Pass2Slot {
    seq: usize,
    blob_buf: Vec<u8>,
    raw_buf: Vec<u8>,
    blob: Blob,
    block: Pass2PrimitiveBlock,
}

impl Pass2Slot {
    fn new() -> Self {
        Self {
            seq: 0,
            blob_buf: Vec::new(),
            raw_buf: Vec::new(),
            blob: Blob::default(),
            block: Pass2PrimitiveBlock::default(),
        }
    }
}

fn decode_pass2_slot(slot: &mut Pass2Slot, decompressor: &mut Decompress) -> Result<()> {
    slot.blob.clear();
    slot.blob
        .merge(slot.blob_buf.as_slice())
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    let payload = decompress_blob(&slot.blob, decompressor, &mut slot.raw_buf)?;
    slot.block.clear();
    slot.block
        .merge(payload)
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    let granularity = i64::from(slot.block.granularity.unwrap_or(100));
    if granularity <= 0 {
        return Err(MapCreatorError::Pbf(format!(
            "invalid PrimitiveBlock granularity: {granularity}"
        )));
    }
    Ok(())
}

fn consume_pass2_slot(slot: &Pass2Slot, visitor: &mut impl PbfPass2Visitor) -> Result<()> {
    let granularity = i64::from(slot.block.granularity.unwrap_or(100));
    let lat_offset = slot.block.lat_offset.unwrap_or(0);
    let lon_offset = slot.block.lon_offset.unwrap_or(0);
    let strings = decode_string_table(&slot.block.stringtable);
    let mut tag_buf: Vec<(&str, &str)> = Vec::with_capacity(32);

    for group in &slot.block.primitivegroup {
        visit_nodes(
            &group.nodes,
            &strings,
            granularity,
            lat_offset,
            lon_offset,
            &mut tag_buf,
            visitor,
        )?;
        if let Some(dense) = &group.dense {
            visit_dense_nodes(
                dense,
                &strings,
                granularity,
                lat_offset,
                lon_offset,
                &mut tag_buf,
                visitor,
            )?;
        }
    }
    Ok(())
}

fn run_pass2_seekable(
    mut file: File,
    offsets: &[(u64, usize)],
    workers: usize,
    visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    if workers <= 1 {
        let mut decompressor = Decompress::new(true);
        let mut slot = Pass2Slot::new();
        let mut cur_pos = 0u64;
        for &(offset, len) in offsets {
            if cur_pos != offset {
                file.seek(SeekFrom::Start(offset))?;
                cur_pos = offset;
            }
            slot.blob_buf.resize(len, 0);
            file.read_exact(&mut slot.blob_buf)?;
            cur_pos += len as u64;
            decode_pass2_slot(&mut slot, &mut decompressor)?;
            consume_pass2_slot(&slot, visitor)?;
        }
        return Ok(());
    }

    let mut cur_pos = 0u64;
    run_pass2_parallel(workers, visitor, move |slot, idx| {
        let Some(&(offset, len)) = offsets.get(idx) else {
            return Ok(false);
        };
        if cur_pos != offset {
            file.seek(SeekFrom::Start(offset))?;
            cur_pos = offset;
        }
        slot.blob_buf.resize(len, 0);
        file.read_exact(&mut slot.blob_buf)?;
        cur_pos += len as u64;
        Ok(true)
    })
}

fn run_pass2_buffered(
    mut blobs: Vec<Vec<u8>>,
    workers: usize,
    visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    if workers <= 1 {
        let mut decompressor = Decompress::new(true);
        let mut slot = Pass2Slot::new();
        for blob_buf in blobs {
            slot.blob_buf = blob_buf;
            decode_pass2_slot(&mut slot, &mut decompressor)?;
            consume_pass2_slot(&slot, visitor)?;
        }
        return Ok(());
    }

    let mut iter = blobs.drain(..);
    run_pass2_parallel(workers, visitor, move |slot, _idx| match iter.next() {
        Some(buf) => {
            slot.blob_buf = buf;
            Ok(true)
        }
        None => Ok(false),
    })
}

fn run_pass2_parallel<F>(
    workers: usize,
    visitor: &mut impl PbfPass2Visitor,
    mut fill_next_blob: F,
) -> Result<()>
where
    F: FnMut(&mut Pass2Slot, usize) -> Result<bool> + Send,
{
    let pool_size = workers + 1;
    let cancel = AtomicBool::new(false);
    let (recycle_tx, recycle_rx) = mpsc::channel::<Pass2Slot>();
    let (work_tx, work_rx) = mpsc::channel::<Pass2Slot>();
    let (result_tx, result_rx) = mpsc::channel::<(usize, Result<Pass2Slot>)>();

    for _ in 0..pool_size {
        let _ = recycle_tx.send(Pass2Slot::new());
    }

    let work_rx = Mutex::new(work_rx);
    let mut final_res: Result<()> = Ok(());

    std::thread::scope(|s| {
        let reader_result_tx = result_tx.clone();
        let cancel_ref = &cancel;
        s.spawn(move || {
            let mut seq = 0usize;
            loop {
                if cancel_ref.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut slot) = recycle_rx.recv() else {
                    break;
                };
                if cancel_ref.load(Ordering::Relaxed) {
                    break;
                }
                match fill_next_blob(&mut slot, seq) {
                    Ok(true) => {
                        slot.seq = seq;
                        seq += 1;
                        if work_tx.send(slot).is_err() {
                            break;
                        }
                    }
                    Ok(false) => break,
                    Err(e) => {
                        let _ = reader_result_tx.send((seq, Err(e)));
                        break;
                    }
                }
            }
            drop(work_tx);
            drop(reader_result_tx);
        });

        for _ in 0..workers {
            let worker_result_tx = result_tx.clone();
            let work_rx_ref = &work_rx;
            let cancel_ref = &cancel;
            s.spawn(move || {
                let mut decompressor = Decompress::new(true);
                loop {
                    let slot_opt = match work_rx_ref.lock() {
                        Ok(guard) => guard.recv().ok(),
                        Err(_) => None,
                    };
                    let Some(mut slot) = slot_opt else {
                        break;
                    };
                    if cancel_ref.load(Ordering::Relaxed) {
                        continue;
                    }
                    let seq = slot.seq;
                    let res = decode_pass2_slot(&mut slot, &mut decompressor).map(|()| slot);
                    if worker_result_tx.send((seq, res)).is_err() {
                        break;
                    }
                }
                drop(worker_result_tx);
            });
        }
        drop(result_tx);

        let mut recycle_tx = Some(recycle_tx);
        let mut pending: BTreeMap<usize, Result<Pass2Slot>> = BTreeMap::new();
        let mut next_seq = 0usize;

        while let Ok((seq, res)) = result_rx.recv() {
            pending.insert(seq, res);
            while let Some(item) = pending.remove(&next_seq) {
                next_seq += 1;
                match item {
                    Ok(slot) => {
                        if let Err(e) = consume_pass2_slot(&slot, visitor) {
                            final_res = Err(e);
                            cancel.store(true, Ordering::Relaxed);
                            recycle_tx = None;
                            break;
                        }
                        if let Some(tx) = &recycle_tx {
                            let _ = tx.send(slot);
                        }
                    }
                    Err(e) => {
                        final_res = Err(e);
                        cancel.store(true, Ordering::Relaxed);
                        recycle_tx = None;
                        break;
                    }
                }
            }
            if final_res.is_err() {
                break;
            }
        }
        drop(recycle_tx);
    });

    final_res
}

fn validate_osm_header(
    blob_buf: &[u8],
    blob: &mut Blob,
    hb: &mut HeaderBlock,
    decompressor: &mut Decompress,
    raw_buf: &mut Vec<u8>,
) -> Result<()> {
    blob.clear();
    blob.merge(blob_buf)
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    let payload = decompress_blob(blob, decompressor, raw_buf)?;
    hb.clear();
    hb.merge(payload)
        .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
    for feat in &hb.required_features {
        if !matches!(
            feat.as_str(),
            "OsmSchema-V0.6" | "DenseNodes" | "HistoricalInformation"
        ) {
            return Err(MapCreatorError::Pbf(format!(
                "unsupported OSMHeader required feature: {feat}"
            )));
        }
    }
    Ok(())
}

fn decode_string_table(st: &StringTable) -> Vec<Cow<'_, str>> {
    st.s.iter()
        .map(|b| match std::str::from_utf8(b) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(b),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn visit_nodes<'a>(
    nodes: &[PbfNode],
    strings: &'a [Cow<'a, str>],
    granularity: i64,
    lat_offset: i64,
    lon_offset: i64,
    tag_buf: &mut Vec<(&'a str, &'a str)>,
    visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    let fast_100 = granularity == 100 && lat_offset == 0 && lon_offset == 0;
    for n in nodes {
        decode_kv_tags(strings, &n.keys, &n.vals, "node", tag_buf)?;
        let coord = if fast_100 {
            RawCoord::new(scale_lon_fast_100(n.lon)?, scale_lat_fast_100(n.lat)?)
        } else {
            let lat_deg = scale_coord(lat_offset, granularity, n.lat)?;
            let lon_deg = scale_coord(lon_offset, granularity, n.lon)?;
            RawCoord::from_lon_lat(lon_deg, lat_deg)
        };
        if visitor.want_node(n.id) {
            visitor.on_node(n.id, coord, tag_buf)?;
        } else {
            visitor.on_skipped_node();
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn visit_dense_nodes<'a>(
    dense: &DenseNodes,
    strings: &'a [Cow<'a, str>],
    granularity: i64,
    lat_offset: i64,
    lon_offset: i64,
    tag_buf: &mut Vec<(&'a str, &'a str)>,
    visitor: &mut impl PbfPass2Visitor,
) -> Result<()> {
    if dense.lat.len() != dense.id.len() || dense.lon.len() != dense.id.len() {
        return Err(MapCreatorError::Pbf(
            "mismatched DenseNodes id/lat/lon array lengths".into(),
        ));
    }
    let fast_100 = granularity == 100 && lat_offset == 0 && lon_offset == 0;
    let strings_len = strings.len();
    let kv = dense.keys_vals.as_slice();
    let kv_len = kv.len();

    let mut cur_id = 0i64;
    let mut cur_lat = 0i64;
    let mut cur_lon = 0i64;
    let mut kv_idx = 0usize;

    for i in 0..dense.id.len() {
        cur_id = cur_id
            .checked_add(dense.id[i])
            .ok_or_else(|| MapCreatorError::Pbf("dense node id overflow".into()))?;
        cur_lat = cur_lat
            .checked_add(dense.lat[i])
            .ok_or_else(|| MapCreatorError::Pbf("dense node lat overflow".into()))?;
        cur_lon = cur_lon
            .checked_add(dense.lon[i])
            .ok_or_else(|| MapCreatorError::Pbf("dense node lon overflow".into()))?;

        let coord = if fast_100 {
            RawCoord::new(scale_lon_fast_100(cur_lon)?, scale_lat_fast_100(cur_lat)?)
        } else {
            let lat_deg = scale_coord(lat_offset, granularity, cur_lat)?;
            let lon_deg = scale_coord(lon_offset, granularity, cur_lon)?;
            RawCoord::from_lon_lat(lon_deg, lat_deg)
        };
        if !visitor.want_node(cur_id) {
            while kv_idx < kv_len {
                let k = kv[kv_idx];
                kv_idx += 1;
                if k == 0 {
                    break;
                }
                if kv_idx >= kv_len {
                    return Err(MapCreatorError::Pbf(
                        "truncated DenseNodes keys_vals pair".into(),
                    ));
                }
                let v = kv[kv_idx];
                kv_idx += 1;
                if k < 0 || v < 0 {
                    return Err(MapCreatorError::Pbf(
                        "negative DenseNodes string-table index".into(),
                    ));
                }
                if (k as usize) >= strings_len || (v as usize) >= strings_len {
                    return Err(MapCreatorError::Pbf(format!(
                        "string table index out of bounds: {}",
                        if (k as usize) >= strings_len { k } else { v }
                    )));
                }
            }
            visitor.on_skipped_node();
            continue;
        }

        tag_buf.clear();
        while kv_idx < kv_len {
            let k = kv[kv_idx];
            kv_idx += 1;
            if k == 0 {
                break;
            }
            if kv_idx >= kv_len {
                return Err(MapCreatorError::Pbf(
                    "truncated DenseNodes keys_vals pair".into(),
                ));
            }
            let v = kv[kv_idx];
            kv_idx += 1;
            if k < 0 || v < 0 {
                return Err(MapCreatorError::Pbf(
                    "negative DenseNodes string-table index".into(),
                ));
            }
            let ks = get_str(strings, k as usize)?;
            let vs = get_str(strings, v as usize)?;
            tag_buf.push((ks, vs));
        }

        visitor.on_node(cur_id, coord, tag_buf)?;
    }
    Ok(())
}

fn visit_ways<'a>(
    ways: &[PbfWay],
    strings: &'a [Cow<'a, str>],
    tag_buf: &mut Vec<(&'a str, &'a str)>,
    refs_buf: &mut Vec<i64>,
    mut on_way: impl FnMut(i64, &[i64], &[(&str, &str)]) -> Result<()>,
) -> Result<()> {
    for w in ways {
        decode_kv_tags(strings, &w.keys, &w.vals, "way", tag_buf)?;
        refs_buf.clear();
        let mut cur_ref = 0i64;
        for &d in &w.refs {
            cur_ref = cur_ref
                .checked_add(d)
                .ok_or_else(|| MapCreatorError::Pbf("way ref delta overflow".into()))?;
            refs_buf.push(cur_ref);
        }
        on_way(w.id, refs_buf, tag_buf)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn visit_relations<'a>(
    relations: &[PbfRelation],
    strings: &'a [Cow<'a, str>],
    tag_buf: &mut Vec<(&'a str, &'a str)>,
    way_ids_buf: &mut Vec<i64>,
    from_buf: &mut Vec<i64>,
    to_buf: &mut Vec<i64>,
    via_buf: &mut Vec<i64>,
    mut on_relation: impl FnMut(ParsedRelation<'_>) -> Result<()>,
) -> Result<()> {
    for r in relations {
        if r.memids.len() != r.roles_sid.len() || r.memids.len() != r.types.len() {
            return Err(MapCreatorError::Pbf(
                "mismatched relation member array lengths".into(),
            ));
        }
        decode_kv_tags(strings, &r.keys, &r.vals, "relation", tag_buf)?;
        way_ids_buf.clear();
        from_buf.clear();
        to_buf.clear();
        via_buf.clear();

        let mut ref_id = 0i64;
        for ((&dm, &role_sid), &mtype) in r.memids.iter().zip(&r.roles_sid).zip(&r.types) {
            ref_id = ref_id
                .checked_add(dm)
                .ok_or_else(|| MapCreatorError::Pbf("relation memid overflow".into()))?;
            if role_sid < 0 {
                return Err(MapCreatorError::Pbf("negative relation role_sid".into()));
            }
            let role = get_str(strings, role_sid as usize)?;
            match mtype {
                0 => {
                    if role == "via" {
                        via_buf.push(ref_id);
                    }
                }
                1 => {
                    way_ids_buf.push(ref_id);
                    if role == "from" {
                        from_buf.push(ref_id);
                    } else if role == "to" {
                        to_buf.push(ref_id);
                    }
                }
                _ => {}
            }
        }

        on_relation(ParsedRelation {
            id: r.id,
            tags: tag_buf,
            way_ids: way_ids_buf,
            from_wids: from_buf,
            to_wids: to_buf,
            via_nids: via_buf,
        })?;
    }
    Ok(())
}

fn read_len_or_eof<R: Read>(reader: &mut R, buf: &mut [u8; 4]) -> Result<Option<()>> {
    let mut read = 0usize;
    while read < buf.len() {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(MapCreatorError::Pbf(format!(
                    "truncated PBF blob header length ({read} of 4 bytes)"
                )));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(()))
}

fn decompress_blob<'a>(
    blob: &'a Blob,
    decompressor: &mut Decompress,
    raw_buf: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    let (max_size, expected_size) = match blob.raw_size {
        Some(rs) if rs < 0 => {
            return Err(MapCreatorError::Pbf(format!(
                "negative blob raw_size: {rs}"
            )));
        }
        Some(rs) if (rs as u64) > MAX_RAW_BLOB_BYTES => {
            return Err(MapCreatorError::Pbf(format!(
                "blob raw_size exceeds limit: {rs}"
            )));
        }
        Some(rs) => (rs as u64, if rs > 0 { Some(rs as usize) } else { None }),
        None => (MAX_RAW_BLOB_BYTES, None),
    };

    raw_buf.clear();
    if let Some(raw) = blob.raw.as_deref() {
        if raw.len() as u64 > max_size {
            return Err(MapCreatorError::Pbf(
                "raw blob exceeds declared raw_size".into(),
            ));
        }
        if let Some(expected) = expected_size
            && raw.len() != expected
        {
            return Err(MapCreatorError::Pbf(format!(
                "raw blob size mismatch: expected {expected} bytes, got {}",
                raw.len()
            )));
        }
        Ok(raw)
    } else if let Some(zdata) = blob.zlib_data.as_deref() {
        decompressor.reset(true);
        let max_usize = max_size as usize;
        let initial_cap = expected_size
            .unwrap_or_else(|| zdata.len().saturating_mul(3).min(max_usize))
            .min(max_usize);
        raw_buf.reserve(initial_cap);

        let mut in_pos = 0usize;
        loop {
            if raw_buf.len() == raw_buf.capacity() {
                if raw_buf.len() >= max_usize {
                    // Reserve 1 probe byte to distinguish StreamEnd from an oversized stream
                    raw_buf.reserve(1);
                } else {
                    let remaining = max_usize - raw_buf.len();
                    let grow = remaining.min(raw_buf.capacity().max(64 * 1024));
                    raw_buf.reserve(grow);
                }
            }
            let before_in = decompressor.total_in();
            let before_out = decompressor.total_out();
            let status = decompressor
                .decompress_vec(&zdata[in_pos..], raw_buf, FlushDecompress::None)
                .map_err(|e| MapCreatorError::Pbf(format!("zlib decompress error: {e}")))?;
            let consumed = (decompressor.total_in() - before_in) as usize;
            let produced = (decompressor.total_out() - before_out) as usize;
            in_pos += consumed;

            if raw_buf.len() as u64 > max_size {
                return Err(MapCreatorError::Pbf(
                    "zlib blob decompressed size exceeds limit".into(),
                ));
            }

            match status {
                Status::StreamEnd => break,
                Status::Ok => {
                    if consumed == 0 && produced == 0 && in_pos >= zdata.len() {
                        return Err(MapCreatorError::Pbf("truncated zlib blob stream".into()));
                    }
                }
                Status::BufError => {
                    if in_pos >= zdata.len() && produced == 0 {
                        return Err(MapCreatorError::Pbf("truncated zlib blob stream".into()));
                    }
                }
            }
        }

        if let Some(expected) = expected_size
            && raw_buf.len() != expected
        {
            return Err(MapCreatorError::Pbf(format!(
                "zlib blob decompressed size mismatch: expected {expected} bytes, got {}",
                raw_buf.len()
            )));
        }
        Ok(raw_buf.as_slice())
    } else {
        Err(MapCreatorError::Pbf(
            "unsupported PBF blob compression (only raw and zlib supported)".into(),
        ))
    }
}

#[inline]
fn get_str<'a>(strings: &'a [Cow<'a, str>], idx: usize) -> Result<&'a str> {
    strings
        .get(idx)
        .map(Cow::as_ref)
        .ok_or_else(|| MapCreatorError::Pbf(format!("string table index out of bounds: {idx}")))
}

fn decode_kv_tags<'a>(
    strings: &'a [Cow<'a, str>],
    keys: &[u32],
    vals: &[u32],
    kind: &str,
    out: &mut Vec<(&'a str, &'a str)>,
) -> Result<()> {
    if keys.len() != vals.len() {
        return Err(MapCreatorError::Pbf(format!(
            "mismatched {kind} keys/vals length"
        )));
    }
    out.clear();
    for (&k, &v) in keys.iter().zip(vals) {
        out.push((get_str(strings, k as usize)?, get_str(strings, v as usize)?));
    }
    Ok(())
}

#[inline]
fn scale_coord(offset: i64, granularity: i64, raw: i64) -> Result<f64> {
    let scaled = raw
        .checked_mul(granularity)
        .and_then(|v| v.checked_add(offset))
        .ok_or_else(|| MapCreatorError::Pbf("coordinate scaling overflow".into()))?;
    Ok(1e-9 * (scaled as f64))
}

/// Fast integer scaling for standard OSM PBF longitude (`granularity == 100, lon_offset == 0`).
/// Guarantees bit-for-bit parity with `RawCoord::from_lon_lat(scale_coord(0, 100, raw), _)` by
/// falling back to the exact IEEE-754 formula only on exact `.5` microdegree midpoints.
#[inline]
fn scale_lon_fast_100(raw: i64) -> Result<i32> {
    if let Some(shifted) = raw.checked_add(1_800_000_000)
        && (0..=3_600_000_000).contains(&shifted)
    {
        if shifted % 10 != 5 {
            return Ok(((shifted + 5) / 10) as i32);
        }
        let deg = 1e-9 * ((raw * 100) as f64);
        return Ok(((deg + 180.0) * 1_000_000.0 + 0.5) as i32);
    }
    let deg = scale_coord(0, 100, raw)?;
    Ok(((deg + 180.0) * 1_000_000.0 + 0.5) as i32)
}

/// Fast integer scaling for standard OSM PBF latitude (`granularity == 100, lat_offset == 0`).
#[inline]
fn scale_lat_fast_100(raw: i64) -> Result<i32> {
    if let Some(shifted) = raw.checked_add(900_000_000)
        && (0..=1_800_000_000).contains(&shifted)
    {
        if shifted % 10 != 5 {
            return Ok(((shifted + 5) / 10) as i32);
        }
        let deg = 1e-9 * ((raw * 100) as f64);
        return Ok(((deg + 90.0) * 1_000_000.0 + 0.5) as i32);
    }
    let deg = scale_coord(0, 100, raw)?;
    Ok(((deg + 90.0) * 1_000_000.0 + 0.5) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::{Cursor, Write};

    struct NoopVisitor;
    impl PbfVisitor for NoopVisitor {
        fn on_node(&mut self, _: i64, _: RawCoord, _: &[(&str, &str)]) -> Result<()> {
            Ok(())
        }
        fn on_way(&mut self, _: i64, _: &[i64], _: &[(&str, &str)]) -> Result<()> {
            Ok(())
        }
        fn on_relation(&mut self, _: ParsedRelation<'_>) -> Result<()> {
            Ok(())
        }
    }

    fn write_pbf_blob(r#type: &str, blob: &Blob) -> Vec<u8> {
        let blob_bytes = blob.encode_to_vec();
        let bh = BlobHeader {
            r#type: r#type.to_owned(),
            indexdata: None,
            datasize: blob_bytes.len() as i32,
        };
        let bh_bytes = bh.encode_to_vec();
        let mut out = Vec::new();
        out.extend_from_slice(&(bh_bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&bh_bytes);
        out.extend_from_slice(&blob_bytes);
        out
    }

    #[test]
    fn distinguishes_clean_eof_from_truncated_header_length() {
        let mut empty = Cursor::new(Vec::<u8>::new());
        assert!(parse_pbf_reader(&mut empty, &mut NoopVisitor).is_ok());

        for len in 1..=3 {
            let mut trunc = Cursor::new(vec![0u8; len]);
            let err = parse_pbf_reader(&mut trunc, &mut NoopVisitor)
                .expect_err("truncated trailing bytes must error");
            assert!(
                err.to_string().contains("truncated"),
                "unexpected err: {err}"
            );
        }
    }

    #[test]
    fn rejects_invalid_granularity_and_raw_size_mismatch() {
        for bad_gran in [0, -10] {
            let pb = PrimitiveBlock {
                stringtable: StringTable { s: Vec::new() },
                primitivegroup: Vec::new(),
                granularity: Some(bad_gran),
                lat_offset: None,
                lon_offset: None,
            };
            let raw = pb.encode_to_vec();
            let blob = Blob {
                raw: Some(raw.clone()),
                raw_size: Some(raw.len() as i32),
                zlib_data: None,
            };
            let bytes = write_pbf_blob("OSMData", &blob);
            let mut cursor = Cursor::new(bytes);
            assert!(
                parse_pbf_reader(&mut cursor, &mut NoopVisitor).is_err(),
                "granularity {bad_gran} must fail"
            );
        }

        // Declared raw_size larger than actual raw payload
        let blob = Blob {
            raw: Some(vec![1, 2, 3]),
            raw_size: Some(10),
            zlib_data: None,
        };
        let bytes = write_pbf_blob("OSMData", &blob);
        let mut cursor = Cursor::new(bytes);
        assert!(parse_pbf_reader(&mut cursor, &mut NoopVisitor).is_err());
    }

    #[test]
    fn fast_coord_scaling_matches_f64_across_all_remainders_and_edges() {
        let samples = [
            -1_800_000_000i64,
            -1_799_999_995,
            -87_208_975,
            -6,
            -5,
            -4,
            -1,
            0,
            1,
            4,
            5,
            6,
            87_208_970,
            87_208_974,
            87_208_975,
            87_208_976,
            1_799_999_995,
            1_800_000_000,
        ];
        for &raw in &samples {
            let expected_lon = RawCoord::from_lon_lat(scale_coord(0, 100, raw).unwrap(), 0.0).ilon;
            assert_eq!(
                scale_lon_fast_100(raw).unwrap(),
                expected_lon,
                "lon raw={raw}"
            );
        }
        for &raw in &samples {
            if (-900_000_000..=900_000_000).contains(&raw) {
                let expected_lat =
                    RawCoord::from_lon_lat(0.0, scale_coord(0, 100, raw).unwrap()).ilat;
                assert_eq!(
                    scale_lat_fast_100(raw).unwrap(),
                    expected_lat,
                    "lat raw={raw}"
                );
            }
        }
        // Exhaustive check across 20,000 values around Dreieich & equator
        for base in [-50_000i64, 87_200_000] {
            for d in 0..10_000 {
                let raw = base + d;
                let expected_lon =
                    RawCoord::from_lon_lat(scale_coord(0, 100, raw).unwrap(), 0.0).ilon;
                assert_eq!(scale_lon_fast_100(raw).unwrap(), expected_lon);
                let expected_lat =
                    RawCoord::from_lon_lat(0.0, scale_coord(0, 100, raw).unwrap()).ilat;
                assert_eq!(scale_lat_fast_100(raw).unwrap(), expected_lat);
            }
        }
    }

    #[test]
    fn decompress_blob_reuses_decompressor_and_catches_errors() {
        let mut dec = Decompress::new(true);
        let mut raw_buf = Vec::new();

        let payload1 = b"hello brouter pbf compression test".repeat(100);
        let mut enc1 = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc1.write_all(&payload1).unwrap();
        let z1 = enc1.finish().unwrap();

        let blob1 = Blob {
            raw: None,
            raw_size: Some(payload1.len() as i32),
            zlib_data: Some(z1.clone()),
        };
        assert_eq!(
            decompress_blob(&blob1, &mut dec, &mut raw_buf).unwrap(),
            payload1.as_slice()
        );

        // Reuse on a smaller blob without raw_size
        let payload2 = b"short payload";
        let mut enc2 = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc2.write_all(payload2).unwrap();
        let z2 = enc2.finish().unwrap();
        let blob2 = Blob {
            raw: None,
            raw_size: None,
            zlib_data: Some(z2),
        };
        assert_eq!(
            decompress_blob(&blob2, &mut dec, &mut raw_buf).unwrap(),
            payload2.as_slice()
        );

        // Declared raw_size smaller than actual decompressed output must error
        let blob_oversize = Blob {
            raw: None,
            raw_size: Some(10),
            zlib_data: Some(z1.clone()),
        };
        assert!(decompress_blob(&blob_oversize, &mut dec, &mut raw_buf).is_err());

        // Truncated zlib stream must error
        let blob_trunc = Blob {
            raw: None,
            raw_size: Some(payload1.len() as i32),
            zlib_data: Some(z1[..z1.len() / 2].to_vec()),
        };
        assert!(decompress_blob(&blob_trunc, &mut dec, &mut raw_buf).is_err());
    }

    #[test]
    fn two_pass_non_seekable_and_parallel_match_single_pass_on_dreieich() {
        let pbf_bytes = std::fs::read("../../fixtures/map-creator/dreieich.pbf").unwrap();

        #[derive(Default, PartialEq, Eq, Debug)]
        #[allow(clippy::type_complexity)]
        struct Snapshot {
            ways: Vec<(i64, Vec<i64>, Vec<(String, String)>)>,
            rels: Vec<(i64, Vec<i64>, Vec<i64>, Vec<i64>, Vec<i64>)>,
            nodes: Vec<(i64, i32, i32, Vec<(String, String)>)>,
            skipped: u64,
        }

        struct SinglePass(Snapshot);
        impl PbfVisitor for SinglePass {
            fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()> {
                if id % 3 == 0 {
                    self.0.nodes.push((
                        id,
                        coord.ilon,
                        coord.ilat,
                        tags.iter()
                            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                            .collect(),
                    ));
                } else {
                    self.0.skipped += 1;
                }
                Ok(())
            }
            fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(&str, &str)]) -> Result<()> {
                self.0.ways.push((
                    id,
                    node_ids.to_vec(),
                    tags.iter()
                        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                        .collect(),
                ));
                Ok(())
            }
            fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()> {
                self.0.rels.push((
                    rel.id,
                    rel.way_ids.to_vec(),
                    rel.from_wids.to_vec(),
                    rel.to_wids.to_vec(),
                    rel.via_nids.to_vec(),
                ));
                Ok(())
            }
        }

        struct Pass1Rec(Snapshot);
        impl PbfPass1Visitor for Pass1Rec {
            fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(&str, &str)]) -> Result<()> {
                self.0.ways.push((
                    id,
                    node_ids.to_vec(),
                    tags.iter()
                        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                        .collect(),
                ));
                Ok(())
            }
            fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()> {
                self.0.rels.push((
                    rel.id,
                    rel.way_ids.to_vec(),
                    rel.from_wids.to_vec(),
                    rel.to_wids.to_vec(),
                    rel.via_nids.to_vec(),
                ));
                Ok(())
            }
        }

        struct Pass2Rec(Snapshot);
        impl PbfPass2Visitor for Pass2Rec {
            fn want_node(&self, id: i64) -> bool {
                id % 3 == 0
            }
            fn on_skipped_node(&mut self) {
                self.0.skipped += 1;
            }
            fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(&str, &str)]) -> Result<()> {
                self.0.nodes.push((
                    id,
                    coord.ilon,
                    coord.ilat,
                    tags.iter()
                        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                        .collect(),
                ));
                Ok(())
            }
        }

        // The second pass must reject invalid input even when filtering the node.
        let mut filtered = Pass2Rec(Snapshot::default());
        let bad_tag = PbfNode {
            id: 1,
            keys: vec![1],
            vals: vec![1],
            ..Default::default()
        };
        assert!(visit_nodes(&[bad_tag], &[], 100, 0, 0, &mut Vec::new(), &mut filtered).is_err());
        let overflow = DenseNodes {
            id: vec![1],
            lat: vec![i64::MAX],
            lon: vec![0],
            ..Default::default()
        };
        assert!(visit_dense_nodes(&overflow, &[], 100, 0, 0, &mut Vec::new(), &mut filtered).is_err());

        let mut single = SinglePass(Snapshot::default());
        parse_pbf_reader(&mut Cursor::new(&pbf_bytes), &mut single).unwrap();

        // Test non-seekable two-pass (threads = 1 and threads = 4)
        for threads in [1, 4] {
            let mut p1 = Pass1Rec(Snapshot::default());
            let mut reader = Cursor::new(&pbf_bytes);
            let idx = parse_pbf_reader_pass1(&mut reader, threads, &mut p1).unwrap();
            let mut p2 = Pass2Rec(std::mem::take(&mut p1.0));
            parse_pbf_buffered_pass2(idx, threads, &mut p2).unwrap();
            assert_eq!(
                p2.0, single.0,
                "non-seekable two-pass mismatch with threads={threads}"
            );
        }

        // Test seekable file two-pass (threads = 1 and threads = 4)
        let path = Path::new("../../fixtures/map-creator/dreieich.pbf");
        for threads in [1, 4] {
            let mut p1 = Pass1Rec(Snapshot::default());
            let idx = parse_pbf_file_pass1(path, threads, &mut p1).unwrap();
            let mut p2 = Pass2Rec(std::mem::take(&mut p1.0));
            parse_pbf_file_pass2(path, idx, threads, &mut p2).unwrap();
            assert_eq!(
                p2.0, single.0,
                "seekable two-pass mismatch with threads={threads}"
            );
        }
    }
}

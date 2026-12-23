//! Pure-Rust OSM `.pbf` protobuf reader using `prost` + `flate2`.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use brouter_util::RawCoord;
use flate2::read::ZlibDecoder;
use prost::Message;

use crate::error::{MapCreatorError, Result};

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
    #[prost(int64, optional, tag = "32")]
    osmosis_replication_timestamp: Option<i64>,
}

/// Metadata decoded from an OSM `.pbf` `OSMHeader` block.
#[derive(Debug, Clone, Default)]
pub struct PbfHeaderMeta {
    pub has_historical_information: bool,
    pub replication_timestamp: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
struct StringTable {
    #[prost(bytes = "vec", repeated, tag = "1")]
    s: Vec<Vec<u8>>,
}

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

/// Decoded OSM relation members relevant to BRouter (route ways, turn restrictions, and multipolygons).
#[derive(Debug, Clone)]
pub struct ParsedRelation<'a> {
    pub id: i64,
    pub tags: &'a [(String, String)],
    pub way_ids: &'a [i64],
    pub from_wids: &'a [i64],
    pub to_wids: &'a [i64],
    pub via_nids: &'a [i64],
    pub outer_wids: &'a [i64],
    pub inner_wids: &'a [i64],
}

/// Visitor trait invoked while streaming an OSM `.pbf` file.
pub trait PbfVisitor {
    fn on_header(&mut self, _header: PbfHeaderMeta) -> Result<()> {
        Ok(())
    }
    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(String, String)]) -> Result<()>;
    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(String, String)]) -> Result<()>;
    fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()>;
}

/// Streams an OSM `.pbf` file from disk, invoking `visitor` for every node, way, and relation.
pub fn parse_pbf_file(path: &Path, visitor: &mut impl PbfVisitor) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    parse_pbf_reader(&mut reader, visitor)
}

/// Streams an OSM `.pbf` byte stream, invoking `visitor` for every primitive.
pub fn parse_pbf_reader<R: Read>(reader: &mut R, visitor: &mut impl PbfVisitor) -> Result<()> {
    let mut len_buf = [0u8; 4];
    let mut header_buf = Vec::new();
    let mut blob_buf = Vec::new();
    let mut raw_buf = Vec::new();

    let mut tag_buf: Vec<(String, String)> = Vec::with_capacity(32);
    let mut refs_buf: Vec<i64> = Vec::with_capacity(64);
    let mut way_ids_buf: Vec<i64> = Vec::with_capacity(32);
    let mut from_buf: Vec<i64> = Vec::with_capacity(4);
    let mut to_buf: Vec<i64> = Vec::with_capacity(4);
    let mut via_buf: Vec<i64> = Vec::with_capacity(4);
    let mut outer_buf: Vec<i64> = Vec::with_capacity(8);
    let mut inner_buf: Vec<i64> = Vec::with_capacity(4);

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
        let bh = BlobHeader::decode(header_buf.as_slice())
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
            let blob = Blob::decode(blob_buf.as_slice())
                .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
            let payload = decompress_blob(&blob, &mut raw_buf)?;
            let hb = HeaderBlock::decode(payload)
                .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
            let mut has_historical_information = false;
            for feat in &hb.required_features {
                if feat == "HistoricalInformation" {
                    has_historical_information = true;
                }
                if !matches!(
                    feat.as_str(),
                    "OsmSchema-V0.6" | "DenseNodes" | "HistoricalInformation"
                ) {
                    return Err(MapCreatorError::Pbf(format!(
                        "unsupported OSMHeader required feature: {feat}"
                    )));
                }
            }
            let replication_timestamp = hb
                .osmosis_replication_timestamp
                .and_then(|ts| u64::try_from(ts).ok())
                .filter(|&ts| ts > 0);
            visitor.on_header(PbfHeaderMeta {
                has_historical_information,
                replication_timestamp,
            })?;
            continue;
        }
        if bh.r#type != "OSMData" {
            continue;
        }

        let blob = Blob::decode(blob_buf.as_slice())
            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;
        let payload = decompress_blob(&blob, &mut raw_buf)?;

        let block = PrimitiveBlock::decode(payload)
            .map_err(|e| MapCreatorError::Pbf(e.to_string()))?;

        let strings: Vec<String> = block
            .stringtable
            .s
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        let granularity = i64::from(block.granularity.unwrap_or(100));
        if granularity <= 0 {
            return Err(MapCreatorError::Pbf(format!(
                "invalid PrimitiveBlock granularity: {granularity}"
            )));
        }
        let lat_offset = block.lat_offset.unwrap_or(0);
        let lon_offset = block.lon_offset.unwrap_or(0);

        for group in &block.primitivegroup {
            // Standard Nodes
            for n in &group.nodes {
                decode_kv_tags(&strings, &n.keys, &n.vals, "node", &mut tag_buf)?;
                let lat_deg = scale_coord(lat_offset, granularity, n.lat)?;
                let lon_deg = scale_coord(lon_offset, granularity, n.lon)?;
                visitor.on_node(n.id, RawCoord::from_lon_lat(lon_deg, lat_deg), &tag_buf)?;
            }

            // DenseNodes
            if let Some(dense) = &group.dense {
                if dense.lat.len() != dense.id.len() || dense.lon.len() != dense.id.len() {
                    return Err(MapCreatorError::Pbf(
                        "mismatched DenseNodes id/lat/lon array lengths".into(),
                    ));
                }
                let mut cur_id = 0i64;
                let mut cur_lat = 0i64;
                let mut cur_lon = 0i64;
                let mut kv_idx = 0usize;
                let kv_len = dense.keys_vals.len();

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

                    tag_buf.clear();
                    while kv_idx < kv_len {
                        let k = dense.keys_vals[kv_idx];
                        kv_idx += 1;
                        if k == 0 {
                            break;
                        }
                        if kv_idx >= kv_len {
                            return Err(MapCreatorError::Pbf(
                                "truncated DenseNodes keys_vals pair".into(),
                            ));
                        }
                        let v = dense.keys_vals[kv_idx];
                        kv_idx += 1;
                        if k < 0 || v < 0 {
                            return Err(MapCreatorError::Pbf(
                                "negative DenseNodes string-table index".into(),
                            ));
                        }
                        let ks = get_str(&strings, k as usize)?;
                        let vs = get_str(&strings, v as usize)?;
                        tag_buf.push((ks.to_owned(), vs.to_owned()));
                    }

                    let lat_deg = scale_coord(lat_offset, granularity, cur_lat)?;
                    let lon_deg = scale_coord(lon_offset, granularity, cur_lon)?;
                    visitor.on_node(cur_id, RawCoord::from_lon_lat(lon_deg, lat_deg), &tag_buf)?;
                }
            }

            // Ways
            for w in &group.ways {
                decode_kv_tags(&strings, &w.keys, &w.vals, "way", &mut tag_buf)?;
                refs_buf.clear();
                let mut cur_ref = 0i64;
                for &d in &w.refs {
                    cur_ref = cur_ref
                        .checked_add(d)
                        .ok_or_else(|| MapCreatorError::Pbf("way ref delta overflow".into()))?;
                    refs_buf.push(cur_ref);
                }
                visitor.on_way(w.id, &refs_buf, &tag_buf)?;
            }

            // Relations
            for r in &group.relations {
                if r.memids.len() != r.roles_sid.len() || r.memids.len() != r.types.len() {
                    return Err(MapCreatorError::Pbf(
                        "mismatched relation member array lengths".into(),
                    ));
                }
                decode_kv_tags(&strings, &r.keys, &r.vals, "relation", &mut tag_buf)?;
                way_ids_buf.clear();
                from_buf.clear();
                to_buf.clear();
                via_buf.clear();
                outer_buf.clear();
                inner_buf.clear();

                let mut ref_id = 0i64;
                for ((&dm, &role_sid), &mtype) in r
                    .memids
                    .iter()
                    .zip(&r.roles_sid)
                    .zip(&r.types)
                {
                    ref_id = ref_id
                        .checked_add(dm)
                        .ok_or_else(|| MapCreatorError::Pbf("relation memid overflow".into()))?;
                    if role_sid < 0 {
                        return Err(MapCreatorError::Pbf("negative relation role_sid".into()));
                    }
                    let role = get_str(&strings, role_sid as usize)?;
                    match mtype {
                        0 => {
                            // NODE
                            if role == "via" {
                                via_buf.push(ref_id);
                            }
                        }
                        1 => {
                            // WAY
                            way_ids_buf.push(ref_id);
                            if role == "from" {
                                from_buf.push(ref_id);
                            } else if role == "to" {
                                to_buf.push(ref_id);
                            } else if role == "inner" {
                                inner_buf.push(ref_id);
                            } else if role == "outer" || role.is_empty() {
                                outer_buf.push(ref_id);
                            }
                        }
                        _ => {}
                    }
                }

                visitor.on_relation(ParsedRelation {
                    id: r.id,
                    tags: &tag_buf,
                    way_ids: &way_ids_buf,
                    from_wids: &from_buf,
                    to_wids: &to_buf,
                    via_nids: &via_buf,
                    outer_wids: &outer_buf,
                    inner_wids: &inner_buf,
                })?;
            }
        }
    }

    Ok(())
}

const MAX_RAW_BLOB_BYTES: u64 = 64 * 1024 * 1024;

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

fn decompress_blob<'a>(blob: &'a Blob, raw_buf: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    let (max_size, expected_size) = match blob.raw_size {
        Some(rs) if rs < 0 => {
            return Err(MapCreatorError::Pbf(format!("negative blob raw_size: {rs}")));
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
            return Err(MapCreatorError::Pbf("raw blob exceeds declared raw_size".into()));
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
        let dec = ZlibDecoder::new(zdata);
        dec.take(max_size + 1).read_to_end(raw_buf)?;
        if raw_buf.len() as u64 > max_size {
            return Err(MapCreatorError::Pbf(
                "zlib blob decompressed size exceeds limit".into(),
            ));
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
fn get_str(strings: &[String], idx: usize) -> Result<&str> {
    strings
        .get(idx)
        .map(String::as_str)
        .ok_or_else(|| MapCreatorError::Pbf(format!("string table index out of bounds: {idx}")))
}

fn decode_kv_tags(
    strings: &[String],
    keys: &[u32],
    vals: &[u32],
    kind: &str,
    out: &mut Vec<(String, String)>,
) -> Result<()> {
    if keys.len() != vals.len() {
        return Err(MapCreatorError::Pbf(format!(
            "mismatched {kind} keys/vals length"
        )));
    }
    out.clear();
    for (&k, &v) in keys.iter().zip(vals) {
        out.push((
            get_str(strings, k as usize)?.to_owned(),
            get_str(strings, v as usize)?.to_owned(),
        ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct NoopVisitor;
    impl PbfVisitor for NoopVisitor {
        fn on_node(&mut self, _: i64, _: RawCoord, _: &[(String, String)]) -> Result<()> {
            Ok(())
        }
        fn on_way(&mut self, _: i64, _: &[i64], _: &[(String, String)]) -> Result<()> {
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
            assert!(err.to_string().contains("truncated"), "unexpected err: {err}");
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
}

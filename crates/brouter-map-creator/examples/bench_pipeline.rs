//! Reproducible benchmark & bit-for-bit `.rd5` determinism harness for `brouter-map-creator`.
//!
//! Usage:
//!   bench_pipeline generate <work_dir>
//!   bench_pipeline run-dreieich <out_dir> [iters]
//!   bench_pipeline run-synthetic <work_dir> <out_dir> [iters]

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use brouter_map_creator::{BuildStats, MapCreatorConfig, StageTimings, build_segments};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use prost::Message;

type TagList = Vec<(&'static str, &'static str)>;
type NodeRec = (i64, i64, i64, TagList);
type WayRec = (i64, Vec<i64>, TagList);

#[derive(Clone, PartialEq, Message)]
struct BlobHeader {
    #[prost(string, tag = "1")]
    r#type: String,
    #[prost(int32, tag = "3")]
    datasize: i32,
}

#[derive(Clone, PartialEq, Message)]
struct Blob {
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

#[derive(Clone, PartialEq, Message)]
struct PrimitiveBlock {
    #[prost(message, required, tag = "1")]
    stringtable: StringTable,
    #[prost(message, repeated, tag = "2")]
    primitivegroup: Vec<PrimitiveGroup>,
    #[prost(int32, optional, tag = "17")]
    granularity: Option<i32>,
    #[prost(int64, optional, tag = "19")]
    lat_offset: Option<i64>,
    #[prost(int64, optional, tag = "20")]
    lon_offset: Option<i64>,
}

#[derive(Clone, PartialEq, Message)]
struct PrimitiveGroup {
    #[prost(message, optional, tag = "2")]
    dense: Option<DenseNodes>,
    #[prost(message, repeated, tag = "3")]
    ways: Vec<PbfWay>,
    #[prost(message, repeated, tag = "4")]
    relations: Vec<PbfRelation>,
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

struct StrTab {
    items: Vec<Vec<u8>>,
    map: HashMap<String, usize>,
}

impl StrTab {
    fn new() -> Self {
        Self {
            items: vec![Vec::new()], // index 0 is empty string
            map: HashMap::new(),
        }
    }
    fn intern(&mut self, s: &str) -> usize {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.items.len();
        self.items.push(s.as_bytes().to_vec());
        self.map.insert(s.to_owned(), i);
        i
    }
    fn finish(self) -> StringTable {
        StringTable { s: self.items }
    }
}

fn write_blob(out: &mut impl Write, r#type: &str, raw: &[u8]) {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).unwrap();
    let zdata = enc.finish().unwrap();
    let blob = Blob {
        raw_size: Some(raw.len() as i32),
        zlib_data: Some(zdata),
    };
    let blob_bytes = blob.encode_to_vec();
    let bh = BlobHeader {
        r#type: r#type.to_owned(),
        datasize: blob_bytes.len() as i32,
    };
    let bh_bytes = bh.encode_to_vec();
    out.write_all(&(bh_bytes.len() as u32).to_be_bytes())
        .unwrap();
    out.write_all(&bh_bytes).unwrap();
    out.write_all(&blob_bytes).unwrap();
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// Generates a realistic 4-tile (E5_N45, E5_N50, E10_N45, E10_N50) regional PBF + 16 SRTM3 `.hgt` tiles:
/// - 50×50 junctions (2,500) + 5 intermediate nodes per road edge (4,900 road edges) =
///   27,000 routable road nodes, plus 400,000 unroutable building/POI nodes
///   (40,000 building polygons × 4 nodes + 240,000 standalone nodes) ≈ 427,000 total nodes
///   (~94% unroutable building/POI nodes, ~6% routable road network nodes)
/// - 4,900 routable road ways (including border-crossing ways, curved DP chains, bridges,
///   tunnels, oneways)
/// - 40,000 unroutable building polygon ways
/// - 160 route relations across multiple networks + 60 turn restrictions
/// - 16 `.hgt` files (more than old `MAX_CACHED_RASTERS = 8`)
fn generate_synthetic(work_dir: &Path) {
    fs::create_dir_all(work_dir).unwrap();
    let dem_dir = work_dir.join("dem");
    fs::create_dir_all(&dem_dir).unwrap();

    // Generate 16 synthetic SRTM3 `.hgt` tiles (4x4 degrees around lon 8..12, lat 48..52)
    // This spans all 4 5x5 tiles: E5_N45 (8-9,48-49), E5_N50 (8-9,50-51), E10_N45 (10-11,48-49), E10_N50 (10-11,50-51)
    let mut hgt_buf = vec![0u8; 1201 * 1201 * 2];
    for lat_deg in 48..=51 {
        for lon_deg in 8..=11 {
            let base_elev = 150 + (lat_deg - 48) * 35 + (lon_deg - 8) * 20;
            for row in 0..1201usize {
                let row_off = row * 1201 * 2;
                let row_delta = ((row * 7) % 97) as i16;
                for col in 0..1201usize {
                    let elev = (base_elev as i16) + row_delta + ((col * 13) % 53) as i16;
                    let be = elev.to_be_bytes();
                    hgt_buf[row_off + col * 2] = be[0];
                    hgt_buf[row_off + col * 2 + 1] = be[1];
                }
            }
            let fname = format!("N{lat_deg:02}E{lon_deg:03}.hgt");
            fs::write(dem_dir.join(fname), &hgt_buf).unwrap();
        }
    }

    let pbf_path = work_dir.join("synthetic.pbf");
    let mut file =
        std::io::BufWriter::with_capacity(2 * 1024 * 1024, fs::File::create(&pbf_path).unwrap());

    // HeaderBlock
    let hb = HeaderBlock {
        required_features: vec!["OsmSchema-V0.6".into(), "DenseNodes".into()],
    };
    write_blob(&mut file, "OSMHeader", &hb.encode_to_vec());

    // Build road grid covering lon [8.05, 11.95] x lat [48.05, 51.95]
    // 50 x 50 main junctions = 2,500 junctions; 4,900 edges between adjacent junctions
    // with 5 intermediate nodes each => 2,500 + 24,500 = 27,000 routable nodes
    // Plus 400,000 unroutable building/POI nodes => ~427,000 total nodes (~94% unroutable!)
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);
    let mut nodes: Vec<NodeRec> = Vec::with_capacity(460_000);
    let mut next_nid = 1i64;

    let grid_n = 50usize; // 50x50 junctions = 2,500
    let mut junc_ids = vec![vec![0i64; grid_n]; grid_n];
    let mut junc_coords = vec![vec![(0i64, 0i64); grid_n]; grid_n];

    let lon_min = 80_500_000i64; // 8.05 deg in 1e-7 deg (granularity=100)
    let lon_span = 39_000_000i64; // 3.90 deg -> up to 11.95
    let lat_min = 480_500_000i64; // 48.05 deg
    let lat_span = 39_000_000i64; // 3.90 deg -> up to 51.95

    for gx in 0..grid_n {
        for gy in 0..grid_n {
            let lon = lon_min + (lon_span * gx as i64) / (grid_n as i64 - 1);
            let lat = lat_min + (lat_span * gy as i64) / (grid_n as i64 - 1);
            let nid = next_nid;
            next_nid += 1;
            junc_ids[gx][gy] = nid;
            junc_coords[gx][gy] = (lon, lat);
            let mut tags = Vec::new();
            if (gx + gy) % 17 == 0 {
                tags.push(("highway", "traffic_signals"));
            } else if (gx * 3 + gy) % 29 == 0 {
                tags.push(("barrier", "gate"));
                tags.push(("bicycle", "yes"));
            }
            nodes.push((nid, lat, lon, tags));
        }
    }

    // Build routable ways (horizontal + vertical segments across grid, crossing lon=10 and lat=50 borders!)
    let mut road_ways: Vec<WayRec> = Vec::new();
    let mut next_wid = 1i64;
    let highways = [
        "residential",
        "secondary",
        "tertiary",
        "cycleway",
        "track",
        "path",
        "unclassified",
    ];
    let surfaces = [
        "asphalt",
        "paved",
        "gravel",
        "concrete:plates",
        "compacted",
        "fine gravel",
    ];

    let mut add_road = |a: (usize, usize), b: (usize, usize), rng: &mut Rng, nodes: &mut Vec<_>| {
        let (lon0, lat0) = junc_coords[a.0][a.1];
        let (lon1, lat1) = junc_coords[b.0][b.1];
        let mut refs = Vec::with_capacity(8);
        refs.push(junc_ids[a.0][a.1]);
        // 5 intermediate points with slight curve so DP filter has real work
        for s in 1..=5 {
            let t_num = s as i64;
            let wiggle = if s == 3 {
                ((rng.range(400) as i64) - 200) * 10
            } else {
                0
            };
            let lon = lon0 + (lon1 - lon0) * t_num / 6 + wiggle;
            let lat = lat0 + (lat1 - lat0) * t_num / 6 - wiggle / 2;
            let nid = next_nid;
            next_nid += 1;
            nodes.push((nid, lat, lon, Vec::new()));
            refs.push(nid);
        }
        refs.push(junc_ids[b.0][b.1]);
        let wid = next_wid;
        next_wid += 1;
        let hw = highways[rng.range(highways.len() as u64) as usize];
        let surf = surfaces[rng.range(surfaces.len() as u64) as usize];
        let mut tags = vec![("highway", hw), ("surface", surf)];
        if wid % 11 == 0 {
            tags.push(("oneway", "yes"));
        }
        if wid % 19 == 0 {
            tags.push(("bridge", "yes"));
        } else if wid % 23 == 0 {
            tags.push(("tunnel", "yes"));
        }
        if wid % 31 == 0 {
            tags.push(("access", "unknown"));
        }
        road_ways.push((wid, refs, tags));
    };

    for gx in 0..grid_n {
        for gy in 0..grid_n {
            if gx + 1 < grid_n {
                add_road((gx, gy), (gx + 1, gy), &mut rng, &mut nodes);
            }
            if gy + 1 < grid_n {
                add_road((gx, gy), (gx, gy + 1), &mut rng, &mut nodes);
            }
        }
    }

    // Add ~400,000 unroutable building/POI nodes + 40,000 building polygon ways
    let mut building_ways: Vec<WayRec> = Vec::with_capacity(40_000);
    for _ in 0..40_000 {
        let base_lon = lon_min + rng.range(lon_span as u64) as i64;
        let base_lat = lat_min + rng.range(lat_span as u64) as i64;
        let mut brefs = Vec::with_capacity(5);
        for c in 0..4 {
            let nid = next_nid;
            next_nid += 1;
            let dlon = if c == 1 || c == 2 { 1500 } else { 0 };
            let dlat = if c >= 2 { 1500 } else { 0 };
            nodes.push((nid, base_lat + dlat, base_lon + dlon, Vec::new()));
            brefs.push(nid);
        }
        brefs.push(brefs[0]);
        let wid = next_wid;
        next_wid += 1;
        building_ways.push((
            wid,
            brefs,
            vec![("building", "yes"), ("addr:city", "TestCity")],
        ));
    }
    // Plus 240,000 standalone POI/tree/address nodes
    for i in 0..240_000 {
        let nid = next_nid;
        next_nid += 1;
        let lon = lon_min + rng.range(lon_span as u64) as i64;
        let lat = lat_min + rng.range(lat_span as u64) as i64;
        let tags = if i % 3 == 0 {
            vec![("natural", "tree"), ("leaf_type", "broadleaved")]
        } else if i % 3 == 1 {
            vec![("amenity", "bench"), ("backrest", "yes")]
        } else {
            Vec::new()
        };
        nodes.push((nid, lat, lon, tags));
    }

    // Write DenseNodes in blocks of 8,000 nodes each (standard Osmium/Osmosis PBF block size)
    for chunk in nodes.chunks(8000) {
        let mut st = StrTab::new();
        let mut dense = DenseNodes::default();
        let mut prev_id = 0i64;
        let mut prev_lat = 0i64;
        let mut prev_lon = 0i64;
        for (nid, lat, lon, tags) in chunk {
            dense.id.push(*nid - prev_id);
            dense.lat.push(*lat - prev_lat);
            dense.lon.push(*lon - prev_lon);
            prev_id = *nid;
            prev_lat = *lat;
            prev_lon = *lon;
            for &(k, v) in tags {
                dense.keys_vals.push(st.intern(k) as i32);
                dense.keys_vals.push(st.intern(v) as i32);
            }
            dense.keys_vals.push(0);
        }
        let pb = PrimitiveBlock {
            stringtable: st.finish(),
            primitivegroup: vec![PrimitiveGroup {
                dense: Some(dense),
                ways: Vec::new(),
                relations: Vec::new(),
            }],
            granularity: Some(100),
            lat_offset: Some(0),
            lon_offset: Some(0),
        };
        write_blob(&mut file, "OSMData", &pb.encode_to_vec());
    }

    // Write Ways in blocks of 4,000 ways each
    let all_ways = road_ways
        .iter()
        .chain(building_ways.iter())
        .collect::<Vec<_>>();
    for chunk in all_ways.chunks(4000) {
        let mut st = StrTab::new();
        let mut ways_pb = Vec::with_capacity(chunk.len());
        for (wid, refs, tags) in chunk {
            let mut keys = Vec::with_capacity(tags.len());
            let mut vals = Vec::with_capacity(tags.len());
            for &(k, v) in tags {
                keys.push(st.intern(k) as u32);
                vals.push(st.intern(v) as u32);
            }
            let mut drefs = Vec::with_capacity(refs.len());
            let mut prev = 0i64;
            for &r in refs {
                drefs.push(r - prev);
                prev = r;
            }
            ways_pb.push(PbfWay {
                id: *wid,
                keys,
                vals,
                refs: drefs,
            });
        }
        let pb = PrimitiveBlock {
            stringtable: st.finish(),
            primitivegroup: vec![PrimitiveGroup {
                dense: None,
                ways: ways_pb,
                relations: Vec::new(),
            }],
            granularity: Some(100),
            lat_offset: Some(0),
            lon_offset: Some(0),
        };
        write_blob(&mut file, "OSMData", &pb.encode_to_vec());
    }

    // Write 160 route relations + 60 turn restrictions
    {
        let mut st = StrTab::new();
        let mut rels_pb = Vec::new();
        let networks = ["lcn", "rcn", "ncn", "icn"];
        let routes = ["bicycle", "mtb", "hiking"];
        let num_roads = road_ways.len();
        for r_idx in 0..160usize {
            let net = networks[r_idx % networks.len()];
            let rt = routes[r_idx % routes.len()];
            let mut keys = vec![
                st.intern("type") as u32,
                st.intern("route") as u32,
                st.intern("network") as u32,
            ];
            let mut vals = vec![
                st.intern("route") as u32,
                st.intern(rt) as u32,
                st.intern(net) as u32,
            ];
            if r_idx % 5 == 0 {
                keys.push(st.intern("state") as u32);
                vals.push(st.intern("proposed") as u32);
            }
            if r_idx % 7 == 0 {
                keys.push(st.intern("cycle_highway") as u32);
                vals.push(st.intern("yes") as u32);
            }
            let empty_role = st.intern("") as i32;
            let mut memids = Vec::with_capacity(60);
            let mut roles_sid = Vec::with_capacity(60);
            let mut types = Vec::with_capacity(60);
            let mut prev = 0i64;
            let start = (r_idx * 29) % num_roads;
            for step in 0..60 {
                let wid = road_ways[(start + step) % num_roads].0;
                memids.push(wid - prev);
                prev = wid;
                roles_sid.push(empty_role);
                types.push(1); // WAY
            }
            rels_pb.push(PbfRelation {
                id: 10_000 + r_idx as i64,
                keys,
                vals,
                roles_sid,
                memids,
                types,
            });
        }

        // 60 turn restrictions at interior junctions
        let from_role = st.intern("from") as i32;
        let via_role = st.intern("via") as i32;
        let to_role = st.intern("to") as i32;
        for tr_idx in 0..60usize {
            let w1 = &road_ways[tr_idx * 2];
            let w2 = &road_ways[tr_idx * 2 + 1];
            let via_nid = w1.1[0];
            let rest_val = match tr_idx % 3 {
                0 => "no_left_turn",
                1 => "only_straight_on",
                _ => "no_right_turn_on_red",
            };
            let mut keys = vec![st.intern("type") as u32, st.intern("restriction") as u32];
            let mut vals = vec![st.intern("restriction") as u32, st.intern(rest_val) as u32];
            if tr_idx % 2 == 0 {
                keys.push(st.intern("except") as u32);
                vals.push(st.intern("bicycle;psv") as u32);
            }
            let raw_mems = [
                (w1.0, from_role, 1),
                (via_nid, via_role, 0),
                (w2.0, to_role, 1),
            ];
            let mut memids = Vec::new();
            let mut roles_sid = Vec::new();
            let mut types = Vec::new();
            let mut prev = 0i64;
            for (id, role, ty) in raw_mems {
                memids.push(id - prev);
                prev = id;
                roles_sid.push(role);
                types.push(ty);
            }
            rels_pb.push(PbfRelation {
                id: 20_000 + tr_idx as i64,
                keys,
                vals,
                roles_sid,
                memids,
                types,
            });
        }

        let pb = PrimitiveBlock {
            stringtable: st.finish(),
            primitivegroup: vec![PrimitiveGroup {
                dense: None,
                ways: Vec::new(),
                relations: rels_pb,
            }],
            granularity: Some(100),
            lat_offset: Some(0),
            lon_offset: Some(0),
        };
        write_blob(&mut file, "OSMData", &pb.encode_to_vec());
    }

    file.flush().unwrap();
    let pbf_bytes = fs::metadata(&pbf_path).unwrap().len();
    println!(
        "generated synthetic PBF: {} bytes ({} nodes, {} road ways, {} building ways) + 16 .hgt files",
        pbf_bytes,
        nodes.len(),
        road_ways.len(),
        building_ways.len()
    );
}

fn read_vm_status_kib(field: &str) -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            let num = rest.split_whitespace().next()?;
            return num.parse().ok();
        }
    }
    None
}

/// Current resident set size (`VmRSS`) in KiB, or `None` when `/proc/self/status` is unavailable.
fn read_vm_rss_kib() -> Option<u64> {
    read_vm_status_kib("VmRSS:")
}

/// Peak resident set size (`VmHWM`) in KiB, or `None` when `/proc/self/status` is unavailable.
fn read_vm_hwm_kib() -> Option<u64> {
    read_vm_status_kib("VmHWM:")
}

/// Computes a deterministic FNV-1a 128-bit digest of `.rd5` bytes with the 8-byte
/// `creation_time` trailer (`[len-113..len-105]`) zeroed so runs at different timestamps match bit-for-bit.
fn rd5_normalized_digest(path: &Path) -> Result<(usize, u128), String> {
    let mut bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let len = bytes.len();
    if len >= 113 {
        for b in &mut bytes[len - 113..len - 105] {
            *b = 0;
        }
    }
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &b in &bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    Ok((len, h))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Distribution {
    min: f64,
    p25: f64,
    median: f64,
    p75: f64,
    p95: f64,
    max: f64,
    iqr: f64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StageSummary {
    profile_load_ms: Distribution,
    pass1_pbf_ms: Distribution,
    pass2_pbf_ms: Distribution,
    relations_ms: Distribution,
    indexing_dem_ms: Distribution,
    linking_encode_ms: Distribution,
    total_ms: Distribution,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Counts {
    nodes_parsed: u64,
    nodes_kept: u64,
    ways_parsed: u64,
    ways_kept: u64,
    relations_parsed: u64,
    restrictions_parsed: u64,
    segments_written: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SegmentDigest {
    file: String,
    len: usize,
    digest: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BenchmarkReport {
    label: String,
    iterations: usize,
    verify_encoding: bool,
    counts: Counts,
    stages: StageSummary,
    vm_rss_kib_per_iter: Vec<Option<u64>>,
    vm_hwm_kib_per_iter: Vec<Option<u64>>,
    segments: Vec<SegmentDigest>,
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn distribution(values: &[f64]) -> Distribution {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    if sorted.is_empty() {
        return Distribution {
            min: 0.0,
            p25: 0.0,
            median: 0.0,
            p75: 0.0,
            p95: 0.0,
            max: 0.0,
            iqr: 0.0,
        };
    }
    let n = sorted.len();
    let median = if n.is_multiple_of(2) {
        (sorted[n / 2 - 1] + sorted[n / 2]) * 0.5
    } else {
        sorted[n / 2]
    };
    let p25 = percentile_sorted(&sorted, 0.25);
    let p75 = percentile_sorted(&sorted, 0.75);
    let p95 = percentile_sorted(&sorted, 0.95);
    Distribution {
        min: sorted[0],
        p25,
        median,
        p75,
        p95,
        max: sorted[n - 1],
        iqr: p75 - p25,
    }
}

fn summarize_stages(stages: &[StageTimings]) -> StageSummary {
    let pick = |f: fn(&StageTimings) -> f64| -> Distribution {
        let values: Vec<f64> = stages.iter().map(f).collect();
        distribution(&values)
    };
    StageSummary {
        profile_load_ms: pick(|s| s.profile_load_ms),
        pass1_pbf_ms: pick(|s| s.pass1_pbf_ms),
        pass2_pbf_ms: pick(|s| s.pass2_pbf_ms),
        relations_ms: pick(|s| s.relations_ms),
        indexing_dem_ms: pick(|s| s.indexing_dem_ms),
        linking_encode_ms: pick(|s| s.linking_encode_ms),
        total_ms: pick(|s| s.total_ms),
    }
}

fn collect_segment_digests(stats: &BuildStats) -> Result<Vec<SegmentDigest>, String> {
    let mut out = Vec::with_capacity(stats.segments_written.len());
    for seg in &stats.segments_written {
        let (len, digest) = rd5_normalized_digest(seg)?;
        out.push(SegmentDigest {
            file: seg
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_owned(),
            len,
            digest: format!("{digest:032x}"),
        });
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}

fn run_bench(
    label: &str,
    cfg: &MapCreatorConfig,
    iters: usize,
    verify_encoding: bool,
) -> Result<BenchmarkReport, String> {
    let mut stage_samples = Vec::with_capacity(iters);
    let mut rss_samples = Vec::with_capacity(iters);
    let mut hwm_samples = Vec::with_capacity(iters);
    let mut expected_digests: Option<Vec<SegmentDigest>> = None;
    let mut last_stats: Option<BuildStats> = None;

    for iter in 0..iters {
        if cfg.output_dir.exists() {
            fs::remove_dir_all(&cfg.output_dir).map_err(|e| {
                format!(
                    "failed to clean benchmark output dir {}: {e}",
                    cfg.output_dir.display()
                )
            })?;
        }
        let stats = build_segments(cfg)
            .map_err(|e| format!("build_segments failed on iteration {iter}: {e}"))?;
        stage_samples.push(stats.stage_timings.clone());
        rss_samples.push(read_vm_rss_kib());
        hwm_samples.push(read_vm_hwm_kib());

        let digests = collect_segment_digests(&stats)?;
        match &expected_digests {
            Some(expected) if *expected != digests => {
                return Err(format!(
                    "non-deterministic normalized .rd5 digest on iteration {iter}:\n  expected={expected:?}\n  observed={digests:?}"
                ));
            }
            Some(_) => {}
            None => expected_digests = Some(digests),
        }
        last_stats = Some(stats);
    }

    let stats = last_stats.ok_or_else(|| "no benchmark iterations were executed".to_owned())?;
    let report = BenchmarkReport {
        label: label.to_owned(),
        iterations: iters,
        verify_encoding,
        counts: Counts {
            nodes_parsed: stats.nodes_parsed,
            nodes_kept: stats.nodes_kept,
            ways_parsed: stats.ways_parsed,
            ways_kept: stats.ways_kept,
            relations_parsed: stats.relations_parsed,
            restrictions_parsed: stats.restrictions_parsed,
            segments_written: stats.segments_written.len(),
        },
        stages: summarize_stages(&stage_samples),
        vm_rss_kib_per_iter: rss_samples,
        vm_hwm_kib_per_iter: hwm_samples,
        segments: expected_digests.unwrap_or_default(),
    };
    Ok(report)
}

fn format_kib(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |v| format!("{v}KiB"))
}

fn print_report(report: &BenchmarkReport) {
    let c = &report.counts;
    println!(
        "[{}] iters={} verify_encoding={} nodes={}/{} ways={}/{} rels={} restr={} segs={}",
        report.label,
        report.iterations,
        report.verify_encoding,
        c.nodes_kept,
        c.nodes_parsed,
        c.ways_kept,
        c.ways_parsed,
        c.relations_parsed,
        c.restrictions_parsed,
        c.segments_written,
    );
    let stage_rows: [(&str, &Distribution); 7] = [
        ("profile_load", &report.stages.profile_load_ms),
        ("pass1_pbf", &report.stages.pass1_pbf_ms),
        ("pass2_pbf", &report.stages.pass2_pbf_ms),
        ("relations", &report.stages.relations_ms),
        ("indexing_dem", &report.stages.indexing_dem_ms),
        ("linking_encode", &report.stages.linking_encode_ms),
        ("total", &report.stages.total_ms),
    ];
    for (name, d) in stage_rows {
        println!(
            "  {name:<15} min={:8.3}ms median={:8.3}ms p95={:8.3}ms max={:8.3}ms IQR={:8.3}ms",
            d.min, d.median, d.p95, d.max, d.iqr
        );
    }
    let rss_last = report.vm_rss_kib_per_iter.last().copied().flatten();
    let rss_max = report.vm_rss_kib_per_iter.iter().flatten().copied().max();
    let hwm_last = report.vm_hwm_kib_per_iter.last().copied().flatten();
    let hwm_max = report.vm_hwm_kib_per_iter.iter().flatten().copied().max();
    println!(
        "  memory: VmRSS last={} max={} | VmHWM last={} max={}",
        format_kib(rss_last),
        format_kib(rss_max),
        format_kib(hwm_last),
        format_kib(hwm_max),
    );
    for (idx, (rss, hwm)) in report
        .vm_rss_kib_per_iter
        .iter()
        .zip(&report.vm_hwm_kib_per_iter)
        .enumerate()
    {
        println!(
            "  iter[{idx}] VmRSS={} VmHWM={}",
            format_kib(*rss),
            format_kib(*hwm)
        );
    }
    println!(
        "  normalized .rd5 digests identical across all {} iterations",
        report.iterations
    );
    for seg in &report.segments {
        println!("  RD5 {} len={} digest={}", seg.file, seg.len, seg.digest);
    }
}

fn write_json_report(path: &Path, report: &BenchmarkReport) -> Result<(), String> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| format!("failed to serialize benchmark report: {e}"))?;
    fs::write(path, format!("{json}\n"))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    println!("[json] wrote {}", path.display());
    Ok(())
}

fn read_json_report(path: &Path) -> Result<BenchmarkReport, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("failed to parse baseline {}: {e}", path.display()))
}

fn compare_against_baseline(
    current: &BenchmarkReport,
    baseline: &BenchmarkReport,
) -> Result<(), String> {
    if current.segments != baseline.segments {
        return Err(format!(
            "segment digests differ from baseline:\n  baseline={:?}\n  current={:?}",
            baseline.segments, current.segments
        ));
    }
    println!(
        "[compare] normalized .rd5 digests match baseline ({} file(s))",
        current.segments.len()
    );
    let stage_rows: [(&str, &Distribution, &Distribution); 7] = [
        (
            "profile_load",
            &baseline.stages.profile_load_ms,
            &current.stages.profile_load_ms,
        ),
        (
            "pass1_pbf",
            &baseline.stages.pass1_pbf_ms,
            &current.stages.pass1_pbf_ms,
        ),
        (
            "pass2_pbf",
            &baseline.stages.pass2_pbf_ms,
            &current.stages.pass2_pbf_ms,
        ),
        (
            "relations",
            &baseline.stages.relations_ms,
            &current.stages.relations_ms,
        ),
        (
            "indexing_dem",
            &baseline.stages.indexing_dem_ms,
            &current.stages.indexing_dem_ms,
        ),
        (
            "linking_encode",
            &baseline.stages.linking_encode_ms,
            &current.stages.linking_encode_ms,
        ),
        (
            "total",
            &baseline.stages.total_ms,
            &current.stages.total_ms,
        ),
    ];
    for (name, base, cur) in stage_rows {
        let delta_pct = if base.median.abs() > f64::EPSILON {
            (cur.median - base.median) / base.median * 100.0
        } else {
            0.0
        };
        println!(
            "[compare] {name:<15} median {:8.3}ms -> {:8.3}ms ({delta_pct:+6.1}%)",
            base.median, cur.median
        );
    }
    Ok(())
}

#[derive(Debug, Default)]
struct CliFlags {
    json_out: Option<PathBuf>,
    compare_baseline: Option<PathBuf>,
    verify_encoding: bool,
}

#[derive(Debug)]
enum Command {
    Generate {
        work_dir: PathBuf,
    },
    RunDreieich {
        out_dir: PathBuf,
        iters: usize,
        flags: CliFlags,
    },
    RunSynthetic {
        work_dir: PathBuf,
        out_dir: PathBuf,
        iters: usize,
        flags: CliFlags,
    },
}

fn usage() -> String {
    [
        "Usage:",
        "  bench_pipeline generate <work_dir>",
        "  bench_pipeline run-dreieich <out_dir> [iters] [--json-out <path>] [--compare-baseline <path>] [--verify-encoding]",
        "  bench_pipeline run-synthetic <work_dir> <out_dir> [iters] [--json-out <path>] [--compare-baseline <path>] [--verify-encoding]",
    ]
    .join("\n")
}

fn parse_iters(text: &str) -> Result<usize, String> {
    let iters = text
        .parse::<usize>()
        .map_err(|_| format!("invalid iteration count `{text}`: expected a positive integer"))?;
    if iters == 0 {
        return Err("iteration count must be >= 1".to_owned());
    }
    Ok(iters)
}

fn parse_cli(args: &[String]) -> Result<Command, String> {
    let Some(cmd) = args.get(1).map(String::as_str) else {
        return Err(usage());
    };
    let mut flags = CliFlags::default();
    let mut positional = Vec::new();
    let mut i = 2usize;
    while i < args.len() {
        match args[i].as_str() {
            "--json-out" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--json-out requires a path argument".to_owned())?;
                flags.json_out = Some(PathBuf::from(value));
                i += 2;
            }
            "--compare-baseline" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--compare-baseline requires a path argument".to_owned())?;
                flags.compare_baseline = Some(PathBuf::from(value));
                i += 2;
            }
            "--verify-encoding" => {
                flags.verify_encoding = true;
                i += 1;
            }
            arg if arg.starts_with("--") => {
                return Err(format!("unknown option `{arg}`\n{}", usage()));
            }
            arg => {
                positional.push(arg.to_owned());
                i += 1;
            }
        }
    }

    match cmd {
        "generate" => {
            if positional.len() != 1 {
                return Err(format!(
                    "generate requires exactly <work_dir>\n{}",
                    usage()
                ));
            }
            Ok(Command::Generate {
                work_dir: PathBuf::from(&positional[0]),
            })
        }
        "run-dreieich" => {
            if positional.is_empty() || positional.len() > 2 {
                return Err(format!(
                    "run-dreieich requires <out_dir> [iters]\n{}",
                    usage()
                ));
            }
            let iters = match positional.get(1) {
                Some(text) => parse_iters(text)?,
                None => 5,
            };
            Ok(Command::RunDreieich {
                out_dir: PathBuf::from(&positional[0]),
                iters,
                flags,
            })
        }
        "run-synthetic" => {
            if positional.len() < 2 || positional.len() > 3 {
                return Err(format!(
                    "run-synthetic requires <work_dir> <out_dir> [iters]\n{}",
                    usage()
                ));
            }
            let iters = match positional.get(2) {
                Some(text) => parse_iters(text)?,
                None => 3,
            };
            Ok(Command::RunSynthetic {
                work_dir: PathBuf::from(&positional[0]),
                out_dir: PathBuf::from(&positional[1]),
                iters,
                flags,
            })
        }
        other => Err(format!("unknown subcommand `{other}`\n{}", usage())),
    }
}

fn execute_command(cmd: Command) -> Result<(), String> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let profiles = repo_root.join("fixtures/profiles2");
    match cmd {
        Command::Generate { work_dir } => {
            generate_synthetic(&work_dir);
            Ok(())
        }
        Command::RunDreieich {
            out_dir,
            iters,
            flags,
        } => {
            let cfg = MapCreatorConfig {
                pbf_path: repo_root.join("fixtures/map-creator/dreieich.pbf"),
                lookups_path: profiles.join("lookups.dat"),
                filter_profile_path: profiles.join("all.brf"),
                report_profile_path: Some(profiles.join("trekking.brf")),
                check_profile_path: Some(profiles.join("softaccess.brf")),
                elevation_dir: Some(repo_root.join("fixtures/map-creator")),
                elevation_fallback_dir: None,
                output_dir: out_dir,
                skip_encoding_check: !flags.verify_encoding,
            };
            let report = run_bench("dreieich", &cfg, iters, flags.verify_encoding)?;
            print_report(&report);
            if let Some(path) = &flags.json_out {
                write_json_report(path, &report)?;
            }
            if let Some(path) = &flags.compare_baseline {
                let baseline = read_json_report(path)?;
                compare_against_baseline(&report, &baseline)?;
            }
            Ok(())
        }
        Command::RunSynthetic {
            work_dir,
            out_dir,
            iters,
            flags,
        } => {
            let cfg = MapCreatorConfig {
                pbf_path: work_dir.join("synthetic.pbf"),
                lookups_path: profiles.join("lookups.dat"),
                filter_profile_path: profiles.join("all.brf"),
                report_profile_path: Some(profiles.join("trekking.brf")),
                check_profile_path: Some(profiles.join("softaccess.brf")),
                elevation_dir: Some(work_dir.join("dem")),
                elevation_fallback_dir: None,
                output_dir: out_dir,
                skip_encoding_check: !flags.verify_encoding,
            };
            let report = run_bench("synthetic", &cfg, iters, flags.verify_encoding)?;
            print_report(&report);
            if let Some(path) = &flags.json_out {
                write_json_report(path, &report)?;
            }
            if let Some(path) = &flags.compare_baseline {
                let baseline = read_json_report(path)?;
                compare_against_baseline(&report, &baseline)?;
            }
            Ok(())
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let result = parse_cli(&args).and_then(execute_command);
    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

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
use std::time::Instant;

use brouter_map_creator::{MapCreatorConfig, build_segments};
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
/// - ~450,000 total nodes (~92% unroutable building/POI nodes, ~8% routable road network nodes)
/// - ~3,600 routable road ways (including border-crossing ways, curved DP chains, bridges, tunnels, oneways)
/// - ~36,000 unroutable building polygon ways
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
    // 60 x 60 main junctions = 3,600 junctions; edges between adjacent junctions with 4 intermediate nodes
    // Total routable nodes: 3,600 + 2 * 60 * 59 * 4 ≈ 31,920 routable nodes
    // Plus 420,000 unroutable building/POI nodes => ~452,000 total nodes (~93% unroutable!)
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

fn read_vm_hwm_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let num = rest.split_whitespace().next()?;
            return num.parse().ok();
        }
    }
    None
}

/// Computes a deterministic FNV-1a 128-bit digest of `.rd5` bytes with the 8-byte
/// `creation_time` trailer (`[len-113..len-105]`) zeroed so runs at different timestamps match bit-for-bit.
fn rd5_normalized_digest(path: &Path) -> (usize, u128) {
    let mut bytes = fs::read(path).unwrap();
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
    (len, h)
}

fn run_bench(label: &str, cfg: &MapCreatorConfig, iters: usize) {
    let mut times_ms = Vec::with_capacity(iters);
    let mut last_stats = None;
    for _ in 0..iters {
        let _ = fs::remove_dir_all(&cfg.output_dir);
        let t0 = Instant::now();
        let stats = build_segments(cfg).expect("build_segments failed");
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        times_ms.push(elapsed);
        last_stats = Some(stats);
    }
    times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = times_ms[times_ms.len() / 2];
    let min = times_ms[0];
    let stats = last_stats.unwrap();
    let hwm = read_vm_hwm_kib().unwrap_or(0);
    println!(
        "[{label}] iters={iters} min={min:.2}ms median={median:.2}ms VmHWM={hwm}KiB nodes={}/{} ways={}/{} rels={} restr={} segs={}",
        stats.nodes_kept,
        stats.nodes_parsed,
        stats.ways_kept,
        stats.ways_parsed,
        stats.relations_parsed,
        stats.restrictions_parsed,
        stats.segments_written.len()
    );
    for seg in &stats.segments_written {
        let (len, digest) = rd5_normalized_digest(seg);
        println!(
            "  RD5 {} len={} digest={digest:032x}",
            seg.file_name().unwrap().to_string_lossy(),
            len
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let profiles = repo_root.join("fixtures/profiles2");

    match args.get(1).map(String::as_str) {
        Some("generate") => {
            let work_dir = PathBuf::from(&args[2]);
            generate_synthetic(&work_dir);
        }
        Some("run-dreieich") => {
            let out_dir = PathBuf::from(&args[2]);
            let iters: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);
            let cfg = MapCreatorConfig {
                pbf_path: repo_root.join("fixtures/map-creator/dreieich.pbf"),
                lookups_path: profiles.join("lookups.dat"),
                filter_profile_path: profiles.join("all.brf"),
                report_profile_path: Some(profiles.join("trekking.brf")),
                check_profile_path: Some(profiles.join("softaccess.brf")),
                elevation_dir: Some(repo_root.join("fixtures/map-creator")),
                elevation_fallback_dir: None,
                output_dir: out_dir,
                skip_encoding_check: true,
            };
            run_bench("dreieich", &cfg, iters);
        }
        Some("run-synthetic") => {
            let work_dir = PathBuf::from(&args[2]);
            let out_dir = PathBuf::from(&args[3]);
            let iters: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(3);
            let cfg = MapCreatorConfig {
                pbf_path: work_dir.join("synthetic.pbf"),
                lookups_path: profiles.join("lookups.dat"),
                filter_profile_path: profiles.join("all.brf"),
                report_profile_path: Some(profiles.join("trekking.brf")),
                check_profile_path: Some(profiles.join("softaccess.brf")),
                elevation_dir: Some(work_dir.join("dem")),
                elevation_fallback_dir: None,
                output_dir: out_dir,
                skip_encoding_check: true,
            };
            run_bench("synthetic", &cfg, iters);
        }
        _ => {
            eprintln!("Usage: bench_pipeline <generate|run-dreieich|run-synthetic> ...");
            std::process::exit(1);
        }
    }
}

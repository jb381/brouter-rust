//! Memory-bounded two-pass OSM `.pbf` POI extractor supporting nodes, ways (open & closed
//! polygons), and multipolygon relations (with outer/inner roles via a temporary way spool).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use brouter_pois::{
    CoveragePolygon, OsmElementType, OsmId, PoiCategory, PoiRecord, PoiSourceExtractMeta,
    classify_tags, extract_poi_record,
};
use brouter_util::RawCoord;
use tracing::{info, warn};

use crate::error::{MapCreatorError, Result};
use crate::pbf::{ParsedRelation, PbfHeaderMeta, PbfVisitor, parse_pbf_file};
use crate::pois::polygon::{polygon_interior_point, polyline_midpoint, stitch_way_rings};

static SPOOL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for extracting POIs from a single OSM `.pbf` file.
#[derive(Debug, Clone)]
pub struct PoiExtractConfig {
    pub pbf_path: PathBuf,
    pub source_id: String,
    pub source_url: Option<String>,
    pub source_sha256: Option<String>,
    pub source_md5: Option<String>,
    /// Explicit geographic coverage polygon(s) for this extract (e.g. Geofabrik `.poly`).
    /// When empty, records are extracted with empty coverage masks (partial/unverified data).
    pub coverage_polygons: Vec<CoveragePolygon>,
    /// Optional scratch directory for the Pass-1 way spool used to resolve multipolygon relations.
    pub work_dir: Option<PathBuf>,
    /// When `true` (default), extracts tagged multipolygon relations in addition to nodes & ways.
    pub include_relations: bool,
    /// Optional override for source snapshot timestamp when PBF header omits replication timestamp.
    pub fallback_source_timestamp: Option<u64>,
}

/// Summary statistics from extracting one `.osm.pbf` file.
#[derive(Debug, Clone, Default)]
pub struct PoiBuildStats {
    pub nodes_scanned: u64,
    pub ways_scanned: u64,
    pub relations_scanned: u64,
    pub node_pois: u64,
    pub way_pois: u64,
    pub relation_pois: u64,
    pub required_node_refs: u64,
    pub unresolved_ways: u64,
    pub unresolved_relations: u64,
}

/// Output of extracting one source `.pbf` extract prior to global dedup & `.bpoi` tile emission.
#[derive(Debug, Clone)]
pub struct ExtractedPoiShard {
    pub source: PoiSourceExtractMeta,
    pub coverage_polygons: Vec<CoveragePolygon>,
    pub include_relations: bool,
    pub records: Vec<PoiRecord>,
    pub stats: PoiBuildStats,
}

struct PendingWay {
    osm_id: OsmId,
    record_template: PoiRecord,
    node_ids: Vec<i64>,
}

struct PendingRelation {
    osm_id: OsmId,
    record_template: PoiRecord,
    outer_wids: Vec<i64>,
    inner_wids: Vec<i64>,
}

struct SpoolFileGuard(Option<PathBuf>);

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct Pass1Visitor {
    include_relations: bool,
    saw_header: bool,
    source_timestamp: Option<u64>,
    way_spool: Option<BufWriter<File>>,
    node_records: Vec<PoiRecord>,
    pending_ways: Vec<PendingWay>,
    pending_relations: Vec<PendingRelation>,
    stats: PoiBuildStats,
}

impl PbfVisitor for Pass1Visitor {
    fn on_header(&mut self, header: PbfHeaderMeta) -> Result<()> {
        self.saw_header = true;
        if header.has_historical_information {
            return Err(MapCreatorError::InvalidData(
                "OSM history PBF (HistoricalInformation) is not supported for POI snapshot builds"
                    .into(),
            ));
        }
        if header.replication_timestamp.is_some() {
            self.source_timestamp = header.replication_timestamp;
        }
        Ok(())
    }

    fn on_node(&mut self, id: i64, coord: RawCoord, tags: &[(String, String)]) -> Result<()> {
        self.stats.nodes_scanned += 1;
        if tags.is_empty() || id < 0 {
            return Ok(());
        }
        let ll = coord.to_lon_lat();
        if let Some(rec) = extract_poi_record(
            OsmId::new(OsmElementType::Node, id as u64),
            ll.lat,
            ll.lon,
            tags,
            &[],
        ) {
            self.node_records.push(rec);
            self.stats.node_pois += 1;
        }
        Ok(())
    }

    fn on_way(&mut self, id: i64, node_ids: &[i64], tags: &[(String, String)]) -> Result<()> {
        self.stats.ways_scanned += 1;
        if node_ids.is_empty() {
            return Ok(());
        }

        // Spool way node-refs to disk for relation assembly in Pass 1 -> Pass 2
        if self.include_relations
            && let Some(writer) = &mut self.way_spool
            && let Ok(len_u32) = u32::try_from(node_ids.len())
        {
            writer.write_all(&id.to_le_bytes())?;
            writer.write_all(&len_u32.to_le_bytes())?;
            for &nid in node_ids {
                writer.write_all(&nid.to_le_bytes())?;
            }
        }

        if tags.is_empty() || id < 0 {
            return Ok(());
        }
        // Only classify when tags match a curated category (avoids allocating for non-POI ways)
        if classify_tags(tags, &[] as &[PoiCategory]).is_none() {
            return Ok(());
        }
        if let Some(template) = extract_poi_record(
            OsmId::new(OsmElementType::Way, id as u64),
            0.0,
            0.0,
            tags,
            &[],
        ) {
            self.pending_ways.push(PendingWay {
                osm_id: template.osm_id,
                record_template: template,
                node_ids: node_ids.to_vec(),
            });
        }
        Ok(())
    }

    fn on_relation(&mut self, rel: ParsedRelation<'_>) -> Result<()> {
        self.stats.relations_scanned += 1;
        if !self.include_relations || rel.tags.is_empty() || rel.id < 0 || rel.outer_wids.is_empty()
        {
            return Ok(());
        }
        let is_multipolygon = rel
            .tags
            .iter()
            .any(|(k, v)| k == "type" && (v == "multipolygon" || v == "boundary"));
        if !is_multipolygon {
            return Ok(());
        }
        if classify_tags(rel.tags, &[] as &[PoiCategory]).is_none() {
            return Ok(());
        }
        if let Some(template) = extract_poi_record(
            OsmId::new(OsmElementType::Relation, rel.id as u64),
            0.0,
            0.0,
            rel.tags,
            &[],
        ) {
            self.pending_relations.push(PendingRelation {
                osm_id: template.osm_id,
                record_template: template,
                outer_wids: rel.outer_wids.to_vec(),
                inner_wids: rel.inner_wids.to_vec(),
            });
        }
        Ok(())
    }
}

/// Compact Pass-2 node coordinate resolver using sorted IDs + parallel `(lon_micro, lat_micro)`
/// (`16 bytes` per required unique node ID, zero `HashMap` allocator overhead).
struct Pass2NodeResolver {
    required_ids: Vec<i64>,
    coords: Vec<(i32, i32)>,
    found: Vec<bool>,
}

impl Pass2NodeResolver {
    fn new(mut required_ids: Vec<i64>) -> Self {
        required_ids.sort_unstable();
        required_ids.dedup();
        let len = required_ids.len();
        Self {
            required_ids,
            coords: vec![(0, 0); len],
            found: vec![false; len],
        }
    }

    fn lookup(&self, id: i64) -> Option<(f64, f64)> {
        let idx = self.required_ids.binary_search(&id).ok()?;
        if !self.found[idx] {
            return None;
        }
        let (lon_m, lat_m) = self.coords[idx];
        Some((f64::from(lon_m) / 1_000_000.0, f64::from(lat_m) / 1_000_000.0))
    }
}

impl PbfVisitor for Pass2NodeResolver {
    fn on_node(&mut self, id: i64, coord: RawCoord, _tags: &[(String, String)]) -> Result<()> {
        if let Ok(idx) = self.required_ids.binary_search(&id) {
            let ll = coord.to_lon_lat();
            let lon_m = (ll.lon * 1_000_000.0)
                .round()
                .clamp(-180_000_000.0, 180_000_000.0) as i32;
            let lat_m = (ll.lat * 1_000_000.0)
                .round()
                .clamp(-90_000_000.0, 90_000_000.0) as i32;
            self.coords[idx] = (lon_m, lat_m);
            self.found[idx] = true;
        }
        Ok(())
    }

    fn on_way(&mut self, _id: i64, _node_ids: &[i64], _tags: &[(String, String)]) -> Result<()> {
        Ok(())
    }

    fn on_relation(&mut self, _rel: ParsedRelation<'_>) -> Result<()> {
        Ok(())
    }
}

fn read_needed_ways_from_spool(
    spool_path: &Path,
    needed_wids: &HashSet<i64>,
) -> Result<HashMap<i64, Vec<i64>>> {
    let mut out = HashMap::with_capacity(needed_wids.len());
    if needed_wids.is_empty() {
        return Ok(out);
    }
    let file = File::open(spool_path)?;
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let mut hdr = [0u8; 12];
    let mut buf = Vec::<u8>::new();

    loop {
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let wid = i64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let count = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        let byte_len = count
            .checked_mul(8)
            .ok_or_else(|| MapCreatorError::InvalidData("way spool entry overflow".into()))?;
        buf.resize(byte_len, 0);
        reader.read_exact(&mut buf)?;
        if needed_wids.contains(&wid) {
            let mut refs = Vec::with_capacity(count);
            for &chunk in buf.as_chunks::<8>().0 {
                refs.push(i64::from_le_bytes(chunk));
            }
            out.insert(wid, refs);
        }
    }
    Ok(out)
}

/// Runs a memory-bounded two-pass extraction on `cfg.pbf_path`, returning normalized [`PoiRecord`]s
/// for nodes, ways (polygons & linear features), and multipolygon relations.
pub fn extract_pois_from_pbf(cfg: &PoiExtractConfig) -> Result<ExtractedPoiShard> {
    let file_bytes = fs::metadata(&cfg.pbf_path).ok().map(|m| m.len());
    let spool_dir = cfg
        .work_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    if cfg.include_relations {
        fs::create_dir_all(&spool_dir)?;
    }

    let spool_path = spool_dir.join(format!(
        ".brouter-poi-ways-{}-{}.spool",
        std::process::id(),
        SPOOL_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _spool_guard = SpoolFileGuard(cfg.include_relations.then(|| spool_path.clone()));
    let way_spool = if cfg.include_relations {
        Some(BufWriter::with_capacity(
            128 * 1024,
            File::create(&spool_path)?,
        ))
    } else {
        None
    };

    let mut pass1 = Pass1Visitor {
        include_relations: cfg.include_relations,
        saw_header: false,
        source_timestamp: cfg.fallback_source_timestamp,
        way_spool,
        node_records: Vec::new(),
        pending_ways: Vec::new(),
        pending_relations: Vec::new(),
        stats: PoiBuildStats::default(),
    };

    info!(
        source = %cfg.source_id,
        pbf = %cfg.pbf_path.display(),
        "POI Pass 1: scanning PBF primitives"
    );
    parse_pbf_file(&cfg.pbf_path, &mut pass1)?;
    if !pass1.saw_header || pass1.stats.nodes_scanned == 0 {
        return Err(MapCreatorError::InvalidData(format!(
            "empty or incomplete OSM PBF `{}` (header={}, nodes_scanned={}); refusing to publish coverage",
            cfg.pbf_path.display(),
            pass1.saw_header,
            pass1.stats.nodes_scanned
        )));
    }
    if let Some(mut w) = pass1.way_spool.take() {
        w.flush()?;
    }

    // Resolve relation member ways from disk spool (if any relations matched)
    let mut needed_rel_wids = HashSet::new();
    for rel in &pass1.pending_relations {
        needed_rel_wids.extend(rel.outer_wids.iter().copied());
        needed_rel_wids.extend(rel.inner_wids.iter().copied());
    }
    let rel_way_nodes = if !needed_rel_wids.is_empty() && cfg.include_relations {
        read_needed_ways_from_spool(&spool_path, &needed_rel_wids)?
    } else {
        HashMap::new()
    };

    // Gather all unique node IDs needed for Pass 2
    let mut required_node_ids = Vec::new();
    for w in &pass1.pending_ways {
        required_node_ids.extend(w.node_ids.iter().copied());
    }
    for refs in rel_way_nodes.values() {
        required_node_ids.extend(refs.iter().copied());
    }

    let mut records = pass1.node_records;
    let mut stats = pass1.stats;

    if !pass1.pending_ways.is_empty() || !pass1.pending_relations.is_empty() {
        let mut resolver = Pass2NodeResolver::new(required_node_ids);
        stats.required_node_refs = resolver.required_ids.len() as u64;
        if !resolver.required_ids.is_empty() {
            info!(
                source = %cfg.source_id,
                ways = pass1.pending_ways.len(),
                relations = pass1.pending_relations.len(),
                unique_nodes = resolver.required_ids.len(),
                "POI Pass 2: resolving way and multipolygon coordinates"
            );
            parse_pbf_file(&cfg.pbf_path, &mut resolver)?;
        }

        for w in pass1.pending_ways {
            let coords: Vec<(f64, f64)> = w
                .node_ids
                .iter()
                .filter_map(|&nid| resolver.lookup(nid))
                .collect();
            if coords.len() != w.node_ids.len() {
                stats.unresolved_ways += 1;
                warn!(
                    osm_id = %w.osm_id,
                    resolved = coords.len(),
                    expected = w.node_ids.len(),
                    "skipping POI way with incomplete node references"
                );
                continue;
            }
            let is_closed = w.node_ids.len() >= 4 && w.node_ids.first() == w.node_ids.last();
            let pt = if is_closed && coords.len() >= 4 {
                let mut ring = coords;
                if ring.first() != ring.last() {
                    ring.push(ring[0]);
                }
                polygon_interior_point(&[ring], &[])
            } else {
                polyline_midpoint(&coords)
            };
            if let Some((lon, lat)) = pt {
                let mut rec = w.record_template;
                rec.lon_micro = (lon * 1_000_000.0)
                    .round()
                    .clamp(-180_000_000.0, 180_000_000.0) as i32;
                rec.lat_micro = (lat * 1_000_000.0)
                    .round()
                    .clamp(-90_000_000.0, 90_000_000.0) as i32;
                records.push(rec);
                stats.way_pois += 1;
            } else {
                stats.unresolved_ways += 1;
                warn!(osm_id = %w.osm_id, "skipping POI way with degenerate geometry");
            }
        }

        for rel in pass1.pending_relations {
            let outer_ways: Vec<Vec<i64>> = rel
                .outer_wids
                .iter()
                .filter_map(|wid| rel_way_nodes.get(wid).cloned())
                .collect();
            let inner_ways: Vec<Vec<i64>> = rel
                .inner_wids
                .iter()
                .filter_map(|wid| rel_way_nodes.get(wid).cloned())
                .collect();
            if outer_ways.len() != rel.outer_wids.len() || inner_ways.len() != rel.inner_wids.len() {
                stats.unresolved_relations += 1;
                warn!(osm_id = %rel.osm_id, "skipping multipolygon POI relation with missing member ways");
                continue;
            }

            let resolve_ring = |node_ring: &[i64]| -> Option<Vec<(f64, f64)>> {
                let mut pts: Vec<(f64, f64)> = node_ring
                    .iter()
                    .filter_map(|&nid| resolver.lookup(nid))
                    .collect();
                if pts.len() != node_ring.len() || pts.len() < 3 {
                    return None;
                }
                if pts.first() != pts.last() {
                    pts.push(pts[0]);
                }
                Some(pts)
            };

            let (Some(outer_rings), Some(inner_rings)) =
                (stitch_way_rings(&outer_ways), stitch_way_rings(&inner_ways))
            else {
                stats.unresolved_relations += 1;
                warn!(osm_id = %rel.osm_id, "skipping multipolygon POI relation with unclosed member ways");
                continue;
            };
            let outers: Option<Vec<Vec<(f64, f64)>>> =
                outer_rings.iter().map(|r| resolve_ring(r)).collect();
            let holes: Option<Vec<Vec<(f64, f64)>>> =
                inner_rings.iter().map(|r| resolve_ring(r)).collect();

            if let (Some(outers), Some(holes)) = (outers, holes)
                && let Some((lon, lat)) = polygon_interior_point(&outers, &holes)
            {
                let mut rec = rel.record_template;
                rec.lon_micro = (lon * 1_000_000.0)
                    .round()
                    .clamp(-180_000_000.0, 180_000_000.0) as i32;
                rec.lat_micro = (lat * 1_000_000.0)
                    .round()
                    .clamp(-90_000_000.0, 90_000_000.0) as i32;
                records.push(rec);
                stats.relation_pois += 1;
            } else {
                stats.unresolved_relations += 1;
                warn!(osm_id = %rel.osm_id, "skipping multipolygon POI relation with incomplete rings");
            }
        }
    }

    // If any matching POI way or relation had missing references, withhold authoritative coverage
    // polygons for this shard so partial/truncated extracts can never suppress live fallback.
    let coverage_polygons = if stats.unresolved_ways > 0 || stats.unresolved_relations > 0 {
        warn!(
            source = %cfg.source_id,
            unresolved_ways = stats.unresolved_ways,
            unresolved_relations = stats.unresolved_relations,
            "withholding authoritative coverage polygons due to incomplete POI geometries"
        );
        Vec::new()
    } else {
        cfg.coverage_polygons.clone()
    };

    let source = PoiSourceExtractMeta {
        id: cfg.source_id.clone(),
        url: cfg.source_url.clone(),
        sha256: cfg.source_sha256.clone(),
        md5: cfg.source_md5.clone(),
        source_timestamp: pass1.source_timestamp,
        bytes: file_bytes,
    };

    Ok(ExtractedPoiShard {
        source,
        coverage_polygons,
        include_relations: cfg.include_relations,
        records,
        stats,
    })
}

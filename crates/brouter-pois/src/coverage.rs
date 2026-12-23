//! Dataset manifest, immutable release pointer, coverage evaluation, and conservative
//! `.poly` polygon-to-32×32-cell rasterization.
//!
//! The fundamental invariant of `brouter-pois` is:
//! **a verified empty result (`0` POIs) must always be distinguishable from incomplete data.**

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::classification::{CLASSIFICATION_SCHEMA_VERSION, classification_schema_fingerprint, schema_fingerprint_hex};
use crate::error::{PoiError, Result};
use crate::geometry::{CoverageMask, TILE_CELL_COUNT, TileCoord, mark_bbox_cells};
use crate::model::{MapBounds, PoiCategory};

/// Storage format version for `.bpoi` containers and manifests.
pub const BPOI_FORMAT_VERSION: u16 = 1;

/// Pointer stored at `pois/v1/current.json` referencing the active immutable release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentReleasePointer {
    pub format_version: u16,
    pub release: String,
    pub schema_version: u32,
    pub schema_fingerprint: String,
    pub updated_at: u64,
}

/// Metadata for a source OSM extract (e.g. a Geofabrik regional `.osm.pbf` + `.poly`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoiSourceExtractMeta {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// Explicit tile storage state in [`PoiManifest`].
///
/// - `Present`: verified `.bpoi` file exists on disk/storage with records and an explicit coverage mask.
/// - `Empty`: covered sub-cells were indexed and verified to contain zero matching POIs (no `.bpoi` file required).
/// - Absent from the manifest map: unknown / unindexed geography.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileState {
    Present,
    Empty,
}

/// Per-tile entry inside [`PoiManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoiManifestTile {
    pub tile: String,
    pub state: TileState,
    pub records: u32,
    pub bytes: u32,
    /// Lowercase 8-char hex BRouter CRC32 (`00000000` for `Empty` tiles).
    pub crc32: String,
    /// 256-char lowercase hex encoding of the 128-byte (32×32) [`CoverageMask`].
    pub coverage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp: Option<u64>,
}

impl PoiManifestTile {
    pub fn tile_coord(&self) -> Result<TileCoord> {
        TileCoord::parse_name(&self.tile)
    }

    pub fn coverage_mask(&self) -> Result<CoverageMask> {
        CoverageMask::from_hex(&self.coverage)
    }

    pub fn parsed_crc32(&self) -> Result<u32> {
        u32::from_str_radix(self.crc32.trim(), 16)
            .map_err(|_| PoiError::InvalidManifest(format!("invalid tile crc32 `{}`", self.crc32)))
    }
}

/// Immutable release manifest stored at `pois/v1/releases/<release>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoiManifest {
    pub format_version: u16,
    pub release: String,
    pub schema_version: u32,
    pub schema_fingerprint: String,
    pub built_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp: Option<u64>,
    #[serde(default)]
    pub supported_element_types: Vec<String>,
    #[serde(default)]
    pub categories: Vec<PoiCategory>,
    #[serde(default)]
    pub attribution: String,
    #[serde(default)]
    pub sources: Vec<PoiSourceExtractMeta>,
    #[serde(default)]
    pub tiles: Vec<PoiManifestTile>,
}

impl PoiManifest {
    /// Checks structural validity and schema compatibility with the running binary.
    pub fn validate(&self) -> Result<BTreeMap<TileCoord, PoiManifestTile>> {
        if self.format_version != BPOI_FORMAT_VERSION {
            return Err(PoiError::InvalidManifest(format!(
                "unsupported format_version {}, expected {BPOI_FORMAT_VERSION}",
                self.format_version
            )));
        }
        if self.release.trim().is_empty()
            || self.release.contains('/')
            || self.release.contains('\\')
            || self.release.contains("..")
        {
            return Err(PoiError::InvalidManifest(format!(
                "invalid release id `{}`",
                self.release
            )));
        }
        let expected_fp = classification_schema_fingerprint();
        let actual_fp = u64::from_str_radix(self.schema_fingerprint.trim(), 16).map_err(|_| {
            PoiError::InvalidManifest(format!(
                "invalid schema_fingerprint `{}`",
                self.schema_fingerprint
            ))
        })?;
        if self.schema_version != CLASSIFICATION_SCHEMA_VERSION || actual_fp != expected_fp {
            return Err(PoiError::IncompatibleSchema {
                expected_version: CLASSIFICATION_SCHEMA_VERSION,
                expected_fingerprint: expected_fp,
                actual_version: self.schema_version,
                actual_fingerprint: actual_fp,
            });
        }

        let mut map = BTreeMap::new();
        for entry in &self.tiles {
            let coord = entry.tile_coord()?;
            let _ = entry.coverage_mask()?;
            let _ = entry.parsed_crc32()?;
            if entry.state == TileState::Empty && (entry.records != 0 || entry.bytes != 0) {
                return Err(PoiError::InvalidManifest(format!(
                    "empty tile {} must have records=0 and bytes=0",
                    entry.tile
                )));
            }
            if map.insert(coord, entry.clone()).is_some() {
                return Err(PoiError::InvalidManifest(format!(
                    "duplicate manifest entry for tile {}",
                    entry.tile
                )));
            }
        }
        Ok(map)
    }

    pub fn is_schema_compatible(&self) -> bool {
        self.format_version == BPOI_FORMAT_VERSION
            && self.schema_version == CLASSIFICATION_SCHEMA_VERSION
            && self.schema_fingerprint.eq_ignore_ascii_case(&schema_fingerprint_hex())
    }
}

/// Authoritative coverage verdict for a POI query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoiCoverage {
    /// Every required spatial cell is covered by verified, schema-compatible index data.
    Complete,
    /// At least one required cell is covered, and at least one required cell is unverified/unavailable.
    Partial,
    /// No required spatial cells are covered.
    Uncovered,
}

/// Summary of cell-level coverage across a query's required tiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageEvaluation {
    pub coverage: PoiCoverage,
    pub required_cells: u32,
    pub covered_cells: u32,
    pub present_tiles: Vec<TileCoord>,
}

/// Evaluates a validated manifest tile index against the query's required `(TileCoord -> CoverageMask)`.
pub fn evaluate_coverage(
    manifest_tiles: &BTreeMap<TileCoord, (PoiManifestTile, CoverageMask)>,
    required: &BTreeMap<TileCoord, CoverageMask>,
) -> CoverageEvaluation {
    let mut required_cells = 0u32;
    let mut covered_cells = 0u32;
    let mut present_tiles = Vec::new();

    for (&tile, req_mask) in required {
        let req_count = req_mask.count_covered();
        required_cells = required_cells.saturating_add(req_count);
        if req_count == 0 {
            continue;
        }
        if let Some((entry, tile_mask)) = manifest_tiles.get(&tile) {
            let hit = req_mask.intersect(tile_mask).count_covered();
            covered_cells = covered_cells.saturating_add(hit);
            if hit > 0 && entry.state == TileState::Present {
                present_tiles.push(tile);
            }
        }
    }

    let coverage = classify_coverage_counts(required_cells, covered_cells);
    CoverageEvaluation {
        coverage,
        required_cells,
        covered_cells,
        present_tiles,
    }
}

pub fn classify_coverage_counts(required_cells: u32, covered_cells: u32) -> PoiCoverage {
    if required_cells == 0 || covered_cells == 0 {
        PoiCoverage::Uncovered
    } else if covered_cells >= required_cells {
        PoiCoverage::Complete
    } else {
        PoiCoverage::Partial
    }
}

// ---------------------------------------------------------------------------
// Osmosis / Geofabrik `.poly` coverage polygon parser & conservative rasterizer
// ---------------------------------------------------------------------------

/// A single outer polygon ring with optional inner exclusion rings (holes), in `(lon, lat)` degrees.
#[derive(Debug, Clone, PartialEq)]
pub struct PolygonRing {
    /// Closed ring vertices `(lon, lat)`.
    pub points: Vec<(f64, f64)>,
    pub bounds: MapBounds,
}

impl PolygonRing {
    pub fn new(mut points: Vec<(f64, f64)>) -> Result<Self> {
        if points.len() < 3 {
            return Err(PoiError::InvalidPolygon(
                "polygon ring must have at least 3 vertices".into(),
            ));
        }
        for &(lon, lat) in &points {
            if !lon.is_finite() || !lat.is_finite() || !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                return Err(PoiError::InvalidPolygon(format!(
                    "polygon vertex out of range: ({lon}, {lat})"
                )));
            }
        }
        if points.first() != points.last() {
            points.push(points[0]);
        }
        let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(lon, lat) in &points {
            west = west.min(lon);
            east = east.max(lon);
            south = south.min(lat);
            north = north.max(lat);
        }
        Ok(Self {
            points,
            bounds: MapBounds {
                south,
                west,
                north,
                east,
            },
        })
    }

    /// Ray-casting point-in-ring test (strictly interior; boundary handled separately).
    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        if x < self.bounds.west
            || x > self.bounds.east
            || y < self.bounds.south
            || y > self.bounds.north
        {
            return false;
        }
        let mut inside = false;
        for edge in self.points.windows(2) {
            let (x1, y1) = edge[0];
            let (x2, y2) = edge[1];
            let crosses = (y1 > y) != (y2 > y);
            if crosses {
                let x_intersect = x1 + (y - y1) * (x2 - x1) / (y2 - y1);
                if x < x_intersect {
                    inside = !inside;
                }
            }
        }
        inside
    }

    /// Returns `true` if any edge of this ring intersects or touches the closed axis-aligned
    /// rectangle `[west, east] × [south, north]`.
    pub fn intersects_rect(&self, rect: MapBounds) -> bool {
        if self.bounds.east < rect.west
            || self.bounds.west > rect.east
            || self.bounds.north < rect.south
            || self.bounds.south > rect.north
        {
            return false;
        }
        for edge in self.points.windows(2) {
            if segment_intersects_rect(edge[0], edge[1], rect) {
                return true;
            }
        }
        false
    }
}

/// Multi-polygon coverage boundary (as published in Geofabrik `.poly` files).
#[derive(Debug, Clone, PartialEq)]
pub struct CoveragePolygon {
    pub name: String,
    pub outers: Vec<PolygonRing>,
    pub holes: Vec<PolygonRing>,
}

impl CoveragePolygon {
    /// Builds a simple rectangular coverage polygon from explicit bounds.
    pub fn from_bbox(name: impl Into<String>, bounds: MapBounds) -> Result<Self> {
        if !bounds.is_valid() {
            return Err(PoiError::InvalidPolygon("invalid bounding box".into()));
        }
        let ring = PolygonRing::new(vec![
            (bounds.west, bounds.south),
            (bounds.east, bounds.south),
            (bounds.east, bounds.north),
            (bounds.west, bounds.north),
        ])?;
        Ok(Self {
            name: name.into(),
            outers: vec![ring],
            holes: Vec::new(),
        })
    }

    /// Returns `true` if `(lon, lat)` is inside at least one outer ring and outside every hole.
    pub fn contains_point(&self, lon: f64, lat: f64) -> bool {
        self.outers.iter().any(|r| r.contains_point(lon, lat))
            && !self.holes.iter().any(|h| h.contains_point(lon, lat))
    }

    /// Returns `true` if the **entire** rectangle `rect` lies cleanly inside this polygon
    /// (excluding holes and excluding any rectangle crossed by an outer or hole boundary edge).
    pub fn strictly_contains_rect(&self, rect: MapBounds) -> bool {
        // Fast reject: check center & all 4 corners
        let cx = 0.5 * (rect.west + rect.east);
        let cy = 0.5 * (rect.south + rect.north);
        let sample_pts = [
            (cx, cy),
            (rect.west, rect.south),
            (rect.east, rect.south),
            (rect.east, rect.north),
            (rect.west, rect.north),
        ];
        if !sample_pts.iter().all(|&(x, y)| self.contains_point(x, y)) {
            return false;
        }
        // Reject if any outer or hole boundary edge passes through or touches the cell interior.
        // Note: a rectangle whose edge coincides with a straight outer boundary edge (e.g. a bbox
        // aligned to whole degrees) is still inside if all corners + center are contained; for
        // general polygons, checking strict interior crossing + hole overlap is exact!
        if self.holes.iter().any(|h| h.intersects_rect(rect)) {
            return false;
        }
        if self
            .outers
            .iter()
            .any(|o| ring_crosses_rect_interior(o, rect))
        {
            return false;
        }
        true
    }

    /// Bounding box enclosing all outer rings.
    pub fn bounds(&self) -> Option<MapBounds> {
        let first = self.outers.first()?.bounds;
        let mut b = first;
        for r in self.outers.iter().skip(1) {
            b.west = b.west.min(r.bounds.west);
            b.east = b.east.max(r.bounds.east);
            b.south = b.south.min(r.bounds.south);
            b.north = b.north.max(r.bounds.north);
        }
        Some(b)
    }
}

/// Parses an Osmosis / Geofabrik `.poly` file into a [`CoveragePolygon`].
///
/// Format:
/// ```text
/// region_name
/// section_name (or !hole_name)
///    lon lat
///    ...
/// END
/// END
/// ```
pub fn parse_poly_str(raw: &str) -> Result<CoveragePolygon> {
    let mut lines = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let name = lines
        .next()
        .ok_or_else(|| PoiError::InvalidPolygon("empty .poly file".into()))?
        .to_owned();

    let mut outers = Vec::new();
    let mut holes = Vec::new();

    while let Some(section_line) = lines.next() {
        if section_line.eq_ignore_ascii_case("END") {
            break;
        }
        let is_hole = section_line.starts_with('!');
        let mut pts = Vec::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.eq_ignore_ascii_case("END") {
                closed = true;
                break;
            }
            let mut parts = line.split_whitespace();
            let lon_s = parts
                .next()
                .ok_or_else(|| PoiError::InvalidPolygon(format!("malformed vertex line `{line}`")))?;
            let lat_s = parts
                .next()
                .ok_or_else(|| PoiError::InvalidPolygon(format!("malformed vertex line `{line}`")))?;
            let lon: f64 = lon_s.parse().map_err(|_| {
                PoiError::InvalidPolygon(format!("invalid longitude `{lon_s}` in .poly"))
            })?;
            let lat: f64 = lat_s.parse().map_err(|_| {
                PoiError::InvalidPolygon(format!("invalid latitude `{lat_s}` in .poly"))
            })?;
            pts.push((lon, lat));
        }
        if !closed {
            return Err(PoiError::InvalidPolygon(format!(
                "unterminated ring `{section_line}` in .poly"
            )));
        }
        let ring = PolygonRing::new(pts)?;
        if is_hole {
            holes.push(ring);
        } else {
            outers.push(ring);
        }
    }

    if outers.is_empty() {
        return Err(PoiError::InvalidPolygon(
            ".poly file contained no outer polygon rings".into(),
        ));
    }

    Ok(CoveragePolygon {
        name,
        outers,
        holes,
    })
}

/// Conservatively rasterizes `polygons` onto 1°×1° tiles' 32×32 sub-cell masks.
///
/// A sub-cell is marked covered **only** when its entire closed area is proven to lie inside at
/// least one source polygon (all corners + center contained, zero hole intersection, zero outer
/// edge crossing the cell interior). Cells straddling a boundary between adjacent extracts remain
/// conservatively unverified rather than risking false empty answers on tiny slivers or gaps.
pub fn rasterize_polygons_to_masks(
    polygons: &[CoveragePolygon],
) -> BTreeMap<TileCoord, CoverageMask> {
    let mut candidate_tiles: BTreeMap<TileCoord, CoverageMask> = BTreeMap::new();
    for poly in polygons {
        if let Some(b) = poly.bounds() {
            mark_bbox_cells(b, &mut candidate_tiles);
        }
    }

    let mut out: BTreeMap<TileCoord, CoverageMask> = BTreeMap::new();
    for (tile, cand_mask) in candidate_tiles {
        let tile_bounds = tile.bounds();
        // Pre-filter polygons whose overall bbox intersects this tile
        let local_polys: Vec<&CoveragePolygon> = polygons
            .iter()
            .filter(|p| {
                p.bounds().is_some_and(|b| {
                    b.east >= tile_bounds.west
                        && b.west <= tile_bounds.east
                        && b.north >= tile_bounds.south
                        && b.south <= tile_bounds.north
                })
            })
            .collect();
        if local_polys.is_empty() {
            continue;
        }

        let mut mask = CoverageMask::EMPTY;
        for cell in cand_mask.iter_set_cells() {
            if cell >= TILE_CELL_COUNT {
                continue;
            }
            let rect = tile.cell_bounds(cell);
            if local_polys.iter().any(|p| p.strictly_contains_rect(rect)) {
                mask.set(cell);
            }
        }
        if !mask.is_empty() {
            out.insert(tile, mask);
        }
    }
    out
}

/// Conservatively rasterizes an explicit complete rectangular coverage bbox (`--coverage-bbox`).
pub fn coverage_masks_for_bbox(bounds: MapBounds) -> Result<BTreeMap<TileCoord, CoverageMask>> {
    let poly = CoveragePolygon::from_bbox("bbox", bounds)?;
    Ok(rasterize_polygons_to_masks(&[poly]))
}

fn ring_crosses_rect_interior(ring: &PolygonRing, rect: MapBounds) -> bool {
    // Shrink rect by tiny epsilon so exact alignment on a straight outer boundary edge doesn't
    // falsely reject a bbox-aligned cell.
    let eps = 1e-9;
    let inner = MapBounds {
        west: rect.west + eps,
        south: rect.south + eps,
        east: rect.east - eps,
        north: rect.north - eps,
    };
    if !inner.is_valid() {
        return false;
    }
    ring.intersects_rect(inner)
}

fn segment_intersects_rect(a: (f64, f64), b: (f64, f64), rect: MapBounds) -> bool {
    clip_segment_to_rect(a, b, rect).is_some()
}

/// Liang-Barsky line-segment clipping against an axis-aligned rectangle.
fn clip_segment_to_rect(
    a: (f64, f64),
    b: (f64, f64),
    rect: MapBounds,
) -> Option<((f64, f64), (f64, f64))> {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;

    let clip = |p: f64, q: f64, t0: &mut f64, t1: &mut f64| -> bool {
        if p.abs() < 1e-15 {
            q >= 0.0
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > *t1 {
                    return false;
                }
                if r > *t0 {
                    *t0 = r;
                }
            } else {
                if r < *t0 {
                    return false;
                }
                if r < *t1 {
                    *t1 = r;
                }
            }
            true
        }
    };

    if !clip(-dx, a.0 - rect.west, &mut t0, &mut t1) {
        return None;
    }
    if !clip(dx, rect.east - a.0, &mut t0, &mut t1) {
        return None;
    }
    if !clip(-dy, a.1 - rect.south, &mut t0, &mut t1) {
        return None;
    }
    if !clip(dy, rect.north - a.1, &mut t0, &mut t1) {
        return None;
    }
    Some(((a.0 + t0 * dx, a.1 + t0 * dy), (a.0 + t1 * dx, a.1 + t1 * dy)))
}

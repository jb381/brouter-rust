//! Storage-independent POI query engine, 20-bucket corridor round-robin ranking, and hybrid
//! result merging.

use std::collections::HashMap;
#[cfg(feature = "codec")]
use std::collections::{BTreeMap, HashSet};

#[cfg(feature = "codec")]
use crate::classification::materialize_osm_poi;
#[cfg(feature = "codec")]
use crate::coverage::{PoiCoverage, classify_coverage_counts, evaluate_coverage};
#[cfg(feature = "codec")]
use crate::error::{PoiError, Result};
use crate::geometry::project_onto_route;
#[cfg(feature = "codec")]
use crate::geometry::{
    plan_corridor_cells, project_onto_route_segments, required_cells_for_bbox, route_length_m,
};
use crate::model::{OsmPoi, RouteSample};
#[cfg(feature = "codec")]
use crate::model::{MapBounds, OsmId};
#[cfg(feature = "codec")]
use crate::protocol::{
    DEFAULT_POI_QUERY_LIMIT, PoiQueryLimits, PoiQueryRequest, PoiQueryResponse, PoiQueryScope,
    PoiResultSource,
};
#[cfg(feature = "codec")]
use crate::source::PoiSource;

const CORRIDOR_BUCKETS: usize = 20;

/// Sorts POIs deterministically: along-route by `route_dist_m` (then `name`, `id`),
/// or in viewport mode by `(category, name, id)`.
pub fn sort_osm_pois(pois: &mut [OsmPoi]) {
    pois.sort_by(|a, b| match (a.route_dist_m, b.route_dist_m) {
        (Some(da), Some(db)) => da
            .partial_cmp(&db)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id)),
        _ => a
            .category
            .id()
            .cmp(b.category.id())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id)),
    });
}

/// Applies 20-bucket round-robin selection along `total_route_dist_m` so dense start/end cities
/// never starve rural stretches when `pois.len() > limit`.
///
/// Returns `(selected_pois, truncated)`.
pub fn rank_corridor_pois(
    mut pois: Vec<OsmPoi>,
    total_route_dist_m: f64,
    limit: usize,
) -> (Vec<OsmPoi>, bool) {
    if limit == 0 {
        return (Vec::new(), !pois.is_empty());
    }
    if pois.len() <= limit {
        sort_osm_pois(&mut pois);
        return (pois, false);
    }

    let mut buckets: Vec<Vec<OsmPoi>> = (0..CORRIDOR_BUCKETS).map(|_| Vec::new()).collect();
    let denom = total_route_dist_m.max(1.0);
    for poi in pois {
        let dist = poi.route_dist_m.unwrap_or(0.0).max(0.0);
        let idx = (((dist / denom) * (CORRIDOR_BUCKETS as f64)).floor() as usize)
            .min(CORRIDOR_BUCKETS - 1);
        buckets[idx].push(poi);
    }
    for bucket in &mut buckets {
        bucket.sort_by(|a, b| {
            let da = a.off_route_m.unwrap_or(f64::INFINITY);
            let db = b.off_route_m.unwrap_or(f64::INFINITY);
            da.partial_cmp(&db)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut selected = Vec::with_capacity(limit);
    let mut round = 0usize;
    while selected.len() < limit {
        let mut progressed = false;
        for bucket in &mut buckets {
            if round < bucket.len() {
                selected.push(bucket[round].clone());
                progressed = true;
                if selected.len() >= limit {
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }

    sort_osm_pois(&mut selected);
    (selected, true)
}

/// Merges verified local POIs with fresher live OSM POIs for partial-coverage hybrid queries.
///
/// Deduplicates by typed OSM ID (`node/…`, `way/…`, `relation/…`), preferring live records when
/// both exist, recomputes route projections if `route_points` is supplied, filters by `radius_m`
/// if present, and applies a single global cap (with 20-bucket corridor ranking when on a route).
pub fn merge_hybrid_pois(
    local_pois: Vec<OsmPoi>,
    live_pois: Vec<OsmPoi>,
    route_points: Option<&[RouteSample]>,
    radius_m: Option<u32>,
    limit: usize,
) -> (Vec<OsmPoi>, bool) {
    let mut by_id: HashMap<String, OsmPoi> =
        HashMap::with_capacity(local_pois.len() + live_pois.len());
    for poi in local_pois {
        by_id.insert(poi.id.clone(), poi);
    }
    // Live records overwrite local records on identical typed OSM ID
    for poi in live_pois {
        by_id.insert(poi.id.clone(), poi);
    }

    let mut merged: Vec<OsmPoi> = by_id
        .into_values()
        .filter_map(|mut poi| {
            if let Some(pts) = route_points {
                let proj = project_onto_route(pts, poi.lon, poi.lat);
                poi.route_dist_m = proj.map(|p| p.cum_dist_m);
                poi.off_route_m = proj.map(|p| p.off_route_m);
            }
            if let Some(r) = radius_m
                && !poi.off_route_m.is_some_and(|off| off <= f64::from(r))
            {
                return None;
            }
            Some(poi)
        })
        .collect();

    if let Some(pts) = route_points
        && radius_m.is_some()
    {
        let total_dist = pts.last().map_or(0.0, |p| p.cum_dist_m);
        rank_corridor_pois(merged, total_dist, limit)
    } else if merged.len() > limit {
        sort_osm_pois(&mut merged);
        merged.truncate(limit);
        (merged, true)
    } else {
        sort_osm_pois(&mut merged);
        (merged, false)
    }
}

#[cfg(feature = "codec")]
fn parse_route_samples(raw: &[[f64; 3]], limits: &PoiQueryLimits) -> Result<Vec<RouteSample>> {
    if raw.len() < 2 {
        return Err(PoiError::InvalidQuery(
            "route must contain at least 2 points".into(),
        ));
    }
    if raw.len() > limits.max_route_vertices {
        return Err(PoiError::LimitExceeded(format!(
            "route vertex count {} exceeds maximum {}",
            raw.len(),
            limits.max_route_vertices
        )));
    }
    let mut out = Vec::with_capacity(raw.len());
    for (idx, &[lon, lat, cum_dist_m]) in raw.iter().enumerate() {
        if !lon.is_finite()
            || !lat.is_finite()
            || !cum_dist_m.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat)
        {
            return Err(PoiError::InvalidQuery(format!(
                "invalid route coordinate at index {idx}"
            )));
        }
        out.push(RouteSample {
            lon,
            lat,
            cum_dist_m,
        });
    }
    let len_m = route_length_m(&out);
    if len_m > limits.max_route_length_m {
        return Err(PoiError::LimitExceeded(format!(
            "route length {:.1} km exceeds maximum {:.0} km",
            len_m / 1000.0,
            limits.max_route_length_m / 1000.0
        )));
    }
    Ok(out)
}

/// Executes a validated bbox or corridor query against a [`PoiSource`].
///
/// Guarantees:
/// - Strict input & DoS validation before scanning tiles.
/// - Never treats missing or corrupt `Present` tiles as `Empty`: downgrades coverage explicitly.
/// - Returns `PoiCoverage::Uncovered` when no snapshot is loaded.
#[cfg(feature = "codec")]
pub fn execute_poi_query(
    source: &dyn PoiSource,
    request: &PoiQueryRequest,
    limits: &PoiQueryLimits,
) -> Result<PoiQueryResponse> {
    if request.categories.is_empty() {
        return Err(PoiError::InvalidQuery(
            "select at least one POI category".into(),
        ));
    }
    let limit = request
        .limit
        .unwrap_or(DEFAULT_POI_QUERY_LIMIT)
        .clamp(1, limits.max_results);

    // Build category bitmask for O(1) per-record filtering
    let mut cat_mask = 0u16;
    for &cat in &request.categories {
        cat_mask |= 1u16 << cat.to_u8();
    }

    enum PreparedScope {
        Bbox {
            bounds: MapBounds,
            route_points: Option<Vec<RouteSample>>,
            required_cells: BTreeMap<crate::geometry::TileCoord, crate::geometry::CoverageMask>,
        },
        Corridor {
            points: Vec<RouteSample>,
            radius_m: u32,
            total_dist_m: f64,
            plan: crate::geometry::CorridorCellPlan,
        },
    }

    let prepared = match &request.scope {
        PoiQueryScope::Bbox {
            bounds: [west, south, east, north],
            route_points,
        } => {
            let bounds = MapBounds {
                south: *south,
                west: *west,
                north: *north,
                east: *east,
            };
            if !bounds.is_valid() {
                return Err(PoiError::InvalidQuery("invalid bounding box".into()));
            }
            if bounds.area_deg_sq() > limits.max_viewport_deg_sq {
                return Err(PoiError::LimitExceeded(format!(
                    "viewport area {:.3} deg² exceeds maximum {:.2} deg²",
                    bounds.area_deg_sq(),
                    limits.max_viewport_deg_sq
                )));
            }
            let route_pts = match route_points {
                Some(raw) if raw.len() >= 2 => Some(parse_route_samples(raw, limits)?),
                _ => None,
            };
            let required_cells = required_cells_for_bbox(bounds);
            if required_cells.len() > limits.max_required_tiles {
                return Err(PoiError::LimitExceeded(format!(
                    "bounding box touches {} tiles (max {})",
                    required_cells.len(),
                    limits.max_required_tiles
                )));
            }
            let total_cells: usize = required_cells
                .values()
                .map(|m| m.count_covered() as usize)
                .sum();
            if total_cells > limits.max_required_cells {
                return Err(PoiError::LimitExceeded(format!(
                    "bounding box touches {total_cells} spatial cells (max {})",
                    limits.max_required_cells
                )));
            }
            PreparedScope::Bbox {
                bounds,
                route_points: route_pts,
                required_cells,
            }
        }
        PoiQueryScope::Corridor { points, radius_m } => {
            if *radius_m < limits.min_corridor_radius_m || *radius_m > limits.max_corridor_radius_m
            {
                return Err(PoiError::InvalidQuery(format!(
                    "corridor radius_m {radius_m} must be in {}..={}",
                    limits.min_corridor_radius_m, limits.max_corridor_radius_m
                )));
            }
            let parsed = parse_route_samples(points, limits)?;
            let total_dist_m = parsed.last().map_or(0.0, |p| p.cum_dist_m);
            let plan = plan_corridor_cells(
                &parsed,
                *radius_m,
                limits.max_required_tiles,
                limits.max_required_cells,
            )?;
            PreparedScope::Corridor {
                points: parsed,
                radius_m: *radius_m,
                total_dist_m,
                plan,
            }
        }
    };

    let required_cells_map = match &prepared {
        PreparedScope::Bbox { required_cells, .. } => required_cells,
        PreparedScope::Corridor { plan, .. } => &plan.required_cells,
    };

    let Some(snapshot) = source.current_snapshot() else {
        let total_req: u32 = required_cells_map
            .values()
            .map(|m| m.count_covered())
            .sum();
        return Ok(PoiQueryResponse {
            source: PoiResultSource::LocalIndex,
            release: None,
            built_at: None,
            source_timestamp: None,
            coverage: PoiCoverage::Uncovered,
            required_cells: total_req,
            covered_cells: 0,
            tiles_read: 0,
            truncated: false,
            pois: Vec::new(),
        });
    };

    let eval = evaluate_coverage(&snapshot.tiles, required_cells_map);

    // Verify manifest capabilities: every requested category must be indexed, and authoritative
    // completeness requires full node + way + relation extraction (never certify Complete on a
    // `--no-relations` or category-subset release).
    let categories_supported = request
        .categories
        .iter()
        .all(|cat| snapshot.manifest.categories.contains(cat));
    let elements_complete = ["node", "way", "relation"]
        .iter()
        .all(|el| snapshot.manifest.supported_element_types.iter().any(|s| s == el));

    let mut covered_cells = eval.covered_cells;
    let mut tiles_read = 0usize;
    let mut scanned_records = 0usize;
    // The blocking query can outlive its HTTP timeout. Bound the product of route
    // length and candidate count as well as each input independently.
    let mut remaining = limits.max_projection_segments;
    let mut charge_projection = |segments: usize| -> Result<()> {
        remaining = remaining.checked_sub(segments).ok_or_else(|| {
            PoiError::LimitExceeded("POI route projection budget exceeded".into())
        })?;
        Ok(())
    };
    let mut seen_ids: HashSet<OsmId> = HashSet::new();
    let mut matches: Vec<OsmPoi> = Vec::new();

    for tile_coord in eval.present_tiles {
        let Some(req_mask) = required_cells_map.get(&tile_coord) else {
            continue;
        };
        let Some((manifest_entry, manifest_mask)) = snapshot.tiles.get(&tile_coord) else {
            continue;
        };
        let effective_mask = req_mask.intersect(manifest_mask);
        let expected_tile_covered = effective_mask.count_covered();

        let loaded = match source.load_tile(&snapshot.manifest.release, tile_coord) {
            Ok(Some(tile)) => tile,
            Ok(None) | Err(_) => {
                // Missing or corrupt `Present` tile NEVER counts as verified empty!
                covered_cells = covered_cells.saturating_sub(expected_tile_covered);
                continue;
            }
        };

        // Cross-check decoded header CRC32 and record_count against the manifest entry so a stale
        // or mismatched tile file can never certify coverage for a different release.
        let expected_crc = manifest_entry.parsed_crc32().ok();
        if loaded.tile != tile_coord
            || expected_crc != Some(loaded.header.crc32)
            || loaded.header.record_count != manifest_entry.records
        {
            covered_cells = covered_cells.saturating_sub(expected_tile_covered);
            continue;
        }

        // Cross-check tile's own embedded coverage mask against the manifest
        let verified_mask = effective_mask.intersect(&loaded.coverage);
        let actual_covered = verified_mask.count_covered();
        if actual_covered < expected_tile_covered {
            covered_cells = covered_cells.saturating_sub(expected_tile_covered - actual_covered);
        }
        tiles_read += 1;

        // The coverage mask certifies completeness, not the existence of individual
        // records. Clipped extracts may still supply valid POIs for a hybrid query.
        for cell in req_mask.iter_set_cells() {
            let range = loaded.cell_record_range(cell);
            for rec_idx in range {
                scanned_records += 1;
                if scanned_records > limits.max_candidate_records {
                    return Err(PoiError::LimitExceeded(format!(
                        "POI query exceeded candidate scan limit ({} records)",
                        limits.max_candidate_records
                    )));
                }
                let Some((osm_id, lon_micro, lat_micro, category, _flags)) =
                    loaded.record_meta(rec_idx)
                else {
                    continue;
                };
                if (cat_mask & (1u16 << category.to_u8())) == 0 {
                    continue;
                }
                if !seen_ids.insert(osm_id) {
                    continue;
                }

                let lon = f64::from(lon_micro) / 1_000_000.0;
                let lat = f64::from(lat_micro) / 1_000_000.0;

                match &prepared {
                    PreparedScope::Bbox {
                        bounds,
                        route_points,
                        ..
                    } => {
                        if !bounds.contains(lon, lat) {
                            continue;
                        }
                        if let Ok(rec) = loaded.read_record(rec_idx) {
                            if let Some(points) = route_points {
                                charge_projection(points.len() - 1)?;
                            }
                            matches.push(materialize_osm_poi(&rec, route_points.as_deref()));
                        }
                    }
                    PreparedScope::Corridor {
                        points,
                        radius_m,
                        plan,
                        ..
                    } => {
                        let segs = plan
                            .cell_segments
                            .get(&(tile_coord, cell as u16))
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        charge_projection(segs.len())?;
                        let Some(proj) = project_onto_route_segments(points, segs, lon, lat) else {
                            continue;
                        };
                        if proj.off_route_m > f64::from(*radius_m) {
                            continue;
                        }
                        if let Ok(rec) = loaded.read_record(rec_idx) {
                            let mut poi = materialize_osm_poi(&rec, None);
                            poi.route_dist_m = Some(proj.cum_dist_m);
                            poi.off_route_m = Some(proj.off_route_m);
                            matches.push(poi);
                        }
                    }
                }
            }
        }
    }

    let (pois, truncated) = match &prepared {
        PreparedScope::Corridor { total_dist_m, .. } => {
            rank_corridor_pois(matches, *total_dist_m, limit)
        }
        PreparedScope::Bbox { .. } => {
            sort_osm_pois(&mut matches);
            if matches.len() > limit {
                matches.truncate(limit);
                (matches, true)
            } else {
                (matches, false)
            }
        }
    };

    let mut final_coverage = classify_coverage_counts(eval.required_cells, covered_cells);
    if (final_coverage == PoiCoverage::Complete && (!categories_supported || !elements_complete))
        || (final_coverage == PoiCoverage::Uncovered && !pois.is_empty())
    {
        final_coverage = PoiCoverage::Partial;
    }
    Ok(PoiQueryResponse {
        source: PoiResultSource::LocalIndex,
        release: Some(snapshot.manifest.release.clone()),
        built_at: Some(snapshot.manifest.built_at),
        source_timestamp: snapshot.manifest.source_timestamp,
        coverage: final_coverage,
        required_cells: eval.required_cells,
        covered_cells,
        tiles_read,
        truncated,
        pois,
    })
}

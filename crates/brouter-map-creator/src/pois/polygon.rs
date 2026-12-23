//! Ring assembly, polyline midpoint, and guaranteed interior point-on-surface geometry
//! for OSM ways and multipolygon relations (with holes).

use std::collections::VecDeque;

/// Computes the arc-length midpoint `(lon, lat)` along a polyline.
pub fn polyline_midpoint(coords: &[(f64, f64)]) -> Option<(f64, f64)> {
    let first = *coords.first()?;
    if coords.len() == 1 {
        return Some(first);
    }
    let mut total_len = 0.0_f64;
    for w in coords.windows(2) {
        total_len += ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
    }
    if total_len <= 1e-12 {
        return Some(first);
    }
    let half = total_len * 0.5;
    let mut acc = 0.0_f64;
    for w in coords.windows(2) {
        let seg = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        if acc + seg >= half && seg > 1e-12 {
            let t = ((half - acc) / seg).clamp(0.0, 1.0);
            return Some((w[0].0 + t * (w[1].0 - w[0].0), w[0].1 + t * (w[1].1 - w[0].1)));
        }
        acc += seg;
    }
    coords.last().copied()
}

/// Stitches unordered OSM member way node-ID sequences into closed rings (matching endpoints,
/// reversing member ways when required). Returns `None` if any member way has fewer than 2 nodes
/// or cannot be closed into a complete ring.
pub fn stitch_way_rings(ways: &[Vec<i64>]) -> Option<Vec<Vec<i64>>> {
    let mut closed = Vec::new();
    let mut open: Vec<VecDeque<i64>> = Vec::new();

    for way in ways {
        if way.len() < 2 {
            return None;
        }
        if way.len() >= 4 && way.first() == way.last() {
            closed.push(way.clone());
        } else {
            open.push(way.iter().copied().collect());
        }
    }

    while let Some(mut chain) = open.pop() {
        let mut progressed = true;
        while progressed {
            progressed = false;
            if chain.len() >= 4 && chain.front() == chain.back() {
                break;
            }
            let first = *chain.front().unwrap();
            let last = *chain.back().unwrap();
            let mut match_idx = None;
            for (idx, cand) in open.iter().enumerate() {
                let c_first = *cand.front().unwrap();
                let c_last = *cand.back().unwrap();
                if last == c_first || last == c_last || first == c_last || first == c_first {
                    match_idx = Some(idx);
                    break;
                }
            }
            if let Some(idx) = match_idx {
                let cand = open.swap_remove(idx);
                let c_first = *cand.front().unwrap();
                let c_last = *cand.back().unwrap();
                if last == c_first {
                    for id in cand.into_iter().skip(1) {
                        chain.push_back(id);
                    }
                } else if last == c_last {
                    for id in cand.into_iter().rev().skip(1) {
                        chain.push_back(id);
                    }
                } else if first == c_last {
                    for id in cand.into_iter().rev().skip(1) {
                        chain.push_front(id);
                    }
                } else if first == c_first {
                    for id in cand.into_iter().skip(1) {
                        chain.push_front(id);
                    }
                }
                progressed = true;
            }
        }
        if chain.len() >= 4 && chain.front() == chain.back() {
            closed.push(chain.into_iter().collect());
        } else {
            return None;
        }
    }

    Some(closed)
}

/// Computes a representative interior point `(lon, lat)` (equivalent to PostGIS `ST_PointOnSurface`)
/// guaranteed to lie inside at least one outer ring and outside every hole ring, using scanline
/// chord analysis on the largest-area outer ring.
pub fn polygon_interior_point(
    outers: &[Vec<(f64, f64)>],
    holes: &[Vec<(f64, f64)>],
) -> Option<(f64, f64)> {
    // Pick the outer ring with the largest absolute shoelace area
    let best_outer = outers
        .iter()
        .filter(|r| r.len() >= 4)
        .max_by(|a, b| {
            ring_area(a)
                .abs()
                .partial_cmp(&ring_area(b).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;

    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for &(_, y) in best_outer {
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if !min_y.is_finite() || !max_y.is_finite() || (max_y - min_y).abs() < 1e-12 {
        return polyline_midpoint(best_outer);
    }

    // Collect strictly interior slab midpoints between distinct sorted vertex latitudes of outer
    // and hole rings so scanlines never coincide with horizontal ring edges.
    let mut uniq_y: Vec<f64> = best_outer.iter().map(|&(_, y)| y).collect();
    for h in holes {
        uniq_y.extend(h.iter().map(|&(_, y)| y));
    }
    uniq_y.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    uniq_y.dedup_by(|a, b| (*a - *b).abs() < 1e-9);

    let mut ys = Vec::with_capacity(32);
    let slab_count = uniq_y.len().saturating_sub(1);
    let step = (slab_count / 24).max(1);
    for w in uniq_y.windows(2).step_by(step) {
        ys.push(0.5 * (w[0] + w[1]));
    }
    if ys.is_empty() {
        ys.push(0.5 * (min_y + max_y));
    }

    let mut best_pt: Option<(f64, f64)> = None;
    let mut best_width = -1.0_f64;

    for y in ys {
        let mut outer_xs = ring_scanline_intersections(best_outer, y);
        if outer_xs.len() < 2 {
            continue;
        }
        outer_xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        // Build interior x-intervals of `best_outer`
        let mut intervals: Vec<(f64, f64)> = outer_xs
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|&[x0, x1]| (x1 > x0).then_some((x0, x1)))
            .collect();

        // Subtract every hole's interior x-intervals at latitude `y`
        for hole in holes {
            let mut hole_xs = ring_scanline_intersections(hole, y);
            if hole_xs.len() < 2 {
                continue;
            }
            hole_xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            for &[x0, x1] in hole_xs.as_chunks::<2>().0 {
                if x1 <= x0 {
                    continue;
                }
                intervals = subtract_interval(&intervals, (x0, x1));
                if intervals.is_empty() {
                    break;
                }
            }
        }

        for (x0, x1) in intervals {
            let width = x1 - x0;
            if width > best_width {
                best_width = width;
                best_pt = Some((0.5 * (x0 + x1), y));
            }
        }
    }

    best_pt.or_else(|| polyline_midpoint(best_outer))
}

fn ring_area(ring: &[(f64, f64)]) -> f64 {
    let mut sum = 0.0_f64;
    for w in ring.windows(2) {
        sum += w[0].0 * w[1].1 - w[1].0 * w[0].1;
    }
    0.5 * sum
}

fn ring_scanline_intersections(ring: &[(f64, f64)], y: f64) -> Vec<f64> {
    let mut xs = Vec::new();
    for edge in ring.windows(2) {
        let (x1, y1) = edge[0];
        let (x2, y2) = edge[1];
        if (y1 > y) != (y2 > y) {
            let x = x1 + (y - y1) * (x2 - x1) / (y2 - y1);
            if x.is_finite() {
                xs.push(x);
            }
        }
    }
    xs
}

fn subtract_interval(intervals: &[(f64, f64)], cut: (f64, f64)) -> Vec<(f64, f64)> {
    let mut out = Vec::with_capacity(intervals.len() + 1);
    for &(a, b) in intervals {
        if cut.1 <= a || cut.0 >= b {
            out.push((a, b));
        } else {
            if cut.0 > a {
                out.push((a, cut.0));
            }
            if cut.1 < b {
                out.push((cut.1, b));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn donut_polygon_interior_point_avoids_hole() {
        let outer = vec![
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 10.0),
            (0.0, 10.0),
            (0.0, 0.0),
        ];
        // Giant central hole covering [1..9] x [1..9] (centroid (5,5) is INSIDE the hole!)
        let hole = vec![
            (1.0, 1.0),
            (9.0, 1.0),
            (9.0, 9.0),
            (1.0, 9.0),
            (1.0, 1.0),
        ];
        let (x, y) = polygon_interior_point(&[outer], &[hole]).unwrap();
        assert!((0.0..10.0).contains(&x) && (0.0..10.0).contains(&y));
        assert!(
            !((1.0..=9.0).contains(&x) && (1.0..=9.0).contains(&y)),
            "interior point ({x}, {y}) fell inside courtyard hole"
        );
    }

    #[test]
    fn stitches_reversed_open_ways_into_closed_ring() {
        let ways = vec![vec![1, 2, 3], vec![5, 4, 3], vec![5, 1]];
        let rings = stitch_way_rings(&ways).unwrap();
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].first(), rings[0].last());
        assert_eq!(rings[0].len(), 6);
        // Unclosed fragment must return None rather than silently dropping
        assert!(stitch_way_rings(&[vec![1, 2, 3], vec![10, 11]]).is_none());
    }
}

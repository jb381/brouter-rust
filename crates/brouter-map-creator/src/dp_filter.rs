//! Douglas-Peucker polyline simplification matching `btools.mapcreator.DPFilter`.

use brouter_util::lon_lat_to_meter_scales;

/// A node along a collapsible way chain passed to [`dp_filter`].
#[derive(Debug, Clone, Copy)]
pub struct DpPoint {
    pub ilon: i32,
    pub ilat: i32,
    pub survivor: bool,
}

/// Marks surviving intermediate points in `points` using BRouter's 0.4 m perpendicular
/// distance threshold (exact port of `btools.mapcreator.DPFilter.doDPFilter`).
pub fn dp_filter(points: &mut [DpPoint]) {
    let mut stack = Vec::with_capacity(16);
    dp_filter_with_stack(points, &mut stack);
}

/// Same as [`dp_filter`], reusing a caller-supplied DFS stack buffer to avoid per-call allocations.
pub fn dp_filter_with_stack(points: &mut [DpPoint], stack: &mut Vec<(usize, usize)>) {
    if points.len() <= 2 {
        return;
    }
    let mut first = 0usize;
    let mut last = points.len() - 1;
    while first < last && points[first + 1].survivor {
        first += 1;
    }
    while first < last && points[last - 1].survivor {
        last -= 1;
    }
    if last - first > 1 {
        dp_iterative(points, first, last, stack);
    }
}

fn dp_iterative(
    points: &mut [DpPoint],
    first: usize,
    last: usize,
    stack: &mut Vec<(usize, usize)>,
) {
    stack.clear();
    stack.push((first, last));
    while let Some((lo, hi)) = stack.pop() {
        let mut max_sq_dist = -1.0f64;
        let mut index: Option<usize> = None;

        let p1 = points[lo];
        let p2 = points[hi];

        let [dlon2m, dlat2m] = lon_lat_to_meter_scales((p1.ilat + p2.ilat) >> 1);
        let p1_ilon_f = f64::from(p1.ilon);
        let p1_ilat_f = f64::from(p1.ilat);
        let d_ilon = f64::from(p2.ilon - p1.ilon);
        let d_ilat = f64::from(p2.ilat - p1.ilat);
        let dx = d_ilon * dlon2m;
        let dy = d_ilat * dlat2m;
        let d2 = dx * dx + dy * dy;

        for (i, p) in points.iter().enumerate().take(hi).skip(lo + 1) {
            let t = if d2 != 0.0 {
                ((f64::from(p.ilon - p1.ilon) * dlon2m * dx
                    + f64::from(p.ilat - p1.ilat) * dlat2m * dy)
                    / d2)
                    .clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dx2 = (f64::from(p.ilon) - (p1_ilon_f + t * d_ilon)) * dlon2m;
            let dy2 = (f64::from(p.ilat) - (p1_ilat_f + t * d_ilat)) * dlat2m;
            let sq_dist = dx2 * dx2 + dy2 * dy2;
            if sq_dist > max_sq_dist {
                index = Some(i);
                max_sq_dist = sq_dist;
            }
        }

        if let Some(idx) = index
            && max_sq_dist >= 0.16
        {
            points[idx].survivor = true;
            if hi - idx > 1 {
                stack.push((idx, hi));
            }
            if idx - lo > 1 {
                stack.push((lo, idx));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dp_filter_removes_collinear_and_keeps_bend() {
        let mut pts = vec![
            DpPoint {
                ilon: 188_700_000,
                ilat: 140_000_000,
                survivor: false,
            },
            DpPoint {
                ilon: 188_700_500,
                ilat: 140_000_250,
                survivor: false,
            }, // collinear on 0->2
            DpPoint {
                ilon: 188_701_000,
                ilat: 140_000_500,
                survivor: false,
            }, // ~55m bend
            DpPoint {
                ilon: 188_702_000,
                ilat: 140_000_000,
                survivor: false,
            },
        ];
        dp_filter(&mut pts);
        assert!(!pts[1].survivor);
        assert!(pts[2].survivor);
    }

    #[test]
    fn dp_filter_prunes_long_collinear_chain_without_stack_overflow() {
        let mut pts: Vec<DpPoint> = (0..20_000)
            .map(|i| DpPoint {
                ilon: 188_700_000 + i * 10,
                ilat: 140_000_000,
                survivor: false,
            })
            .collect();
        dp_filter(&mut pts);
        assert!(pts.iter().all(|p| !p.survivor));
    }
}

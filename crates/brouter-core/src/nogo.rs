//! Nogo circles, polylines, and closed polygons matching `OsmNodeNamed` & `OsmNogoPolygon`.

use brouter_util::{RawCoord, distance, lon_lat_to_meter_scales};

/// A nogo obstacle (hard exclusion when `weight` is `None`, or soft cost penalty when `Some(w)`).
#[derive(Debug, Clone)]
pub struct NogoArea {
    pub name: String,
    pub center: RawCoord,
    /// Bounding circle radius in meters (exact radius for circles, enclosing radius for polygons).
    pub radius: f64,
    /// `None` = hard nogo (NaN in Java); `Some(w)` = soft cost weight per meter (or flat penalty for polyline).
    pub weight: Option<f64>,
    pub polygon: Option<NogoPolygon>,
}

impl NogoArea {
    pub fn circle(name: impl Into<String>, center: RawCoord, radius: f64, weight: Option<f64>) -> Self {
        Self {
            name: name.into(),
            center,
            radius,
            weight,
            polygon: None,
        }
    }

    pub fn polygon(name: impl Into<String>, points: Vec<RawCoord>, closed: bool, weight: Option<f64>) -> Self {
        let poly = NogoPolygon { points, closed };
        let (center, radius) = poly.calc_bounding_circle();
        Self {
            name: name.into(),
            center,
            radius,
            weight,
            polygon: Some(poly),
        }
    }

    pub fn is_hard(&self) -> bool {
        self.weight.is_none()
    }

    /// Returns true if `coord` lies strictly inside this nogo area.
    pub fn contains_point(&self, coord: RawCoord) -> bool {
        let dist = distance(coord.ilon, coord.ilat, self.center.ilon, self.center.ilat);
        if dist >= self.radius {
            return false;
        }
        match &self.polygon {
            None => true,
            Some(poly) if poly.closed => poly.is_within(i64::from(coord.ilon), i64::from(coord.ilat)),
            Some(poly) => poly.is_on_polyline(i64::from(coord.ilon), i64::from(coord.ilat)),
        }
    }

    /// Computes distance of segment `(lon1, lat1) -> (lon2, lat2)` inside a circular nogo.
    pub fn distance_within_circle(
        &self,
        lon1: i32,
        lat1: i32,
        lon2: i32,
        lat2: i32,
        total_segment_length: f64,
    ) -> f64 {
        let [lon2m, lat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
        let dx = f64::from(lon2 - lon1) * lon2m;
        let dy = f64::from(lat2 - lat1) * lat2m;
        let x1 = f64::from(lon1 - self.center.ilon) * lon2m;
        let y1 = f64::from(lat1 - self.center.ilat) * lat2m;

        let a = dx * dx + dy * dy;
        if a == 0.0 {
            return 0.0;
        }
        let b = 2.0 * (x1 * dx + y1 * dy);
        let c = x1 * x1 + y1 * y1 - self.radius * self.radius;
        let disc = b * b - 4.0 * a * c;
        if disc <= 0.0 {
            return 0.0;
        }
        let sqrt_disc = disc.sqrt();
        let t1 = ((-b - sqrt_disc) / (2.0 * a)).clamp(0.0, 1.0);
        let t2 = ((-b + sqrt_disc) / (2.0 * a)).clamp(0.0, 1.0);
        (t2 - t1).max(0.0) * total_segment_length
    }
}

/// Polygon or polyline geometry using Dan Sunday's winding-number & segment intersection algorithms.
#[derive(Debug, Clone)]
pub struct NogoPolygon {
    pub points: Vec<RawCoord>,
    pub closed: bool,
}

impl NogoPolygon {
    pub fn calc_bounding_circle(&self) -> (RawCoord, f64) {
        if self.points.is_empty() {
            return (RawCoord::default(), 0.0);
        }
        let mut cxmin = i32::MAX;
        let mut cxmax = i32::MIN;
        let mut cymin = i32::MAX;
        let mut cymax = i32::MIN;
        for &p in &self.points {
            cxmin = cxmin.min(p.ilon);
            cxmax = cxmax.max(p.ilon);
            cymin = cymin.min(p.ilat);
            cymax = cymax.max(p.ilat);
        }
        let mut cx = ((i64::from(cxmax) + i64::from(cxmin)) / 2) as i32;
        let mut cy = ((i64::from(cymax) + i64::from(cymin)) / 2) as i32;
        let [mut dlon2m, mut dlat2m] = lon_lat_to_meter_scales(cy);
        let mut rad = 0.0f64;

        for _ in 0..64 {
            let mut dmax = 0.0f64;
            let mut i_max: Option<usize> = None;
            for (i, &p) in self.points.iter().enumerate() {
                let x1 = f64::from(cx - p.ilon) * dlon2m;
                let y1 = f64::from(cy - p.ilat) * dlat2m;
                let dist = (x1 * x1 + y1 * y1).sqrt();
                if dist <= rad {
                    continue;
                }
                if dist > dmax {
                    dmax = dist;
                    i_max = Some(i);
                }
            }
            let Some(idx) = i_max else {
                break;
            };
            let dd = 0.5 * (1.0 - rad / dmax);
            let p = self.points[idx];
            cx += (dd * f64::from(p.ilon - cx) + 0.5) as i32;
            cy += (dd * f64::from(p.ilat - cy) + 0.5) as i32;
            let scales = lon_lat_to_meter_scales(cy);
            dlon2m = scales[0];
            dlat2m = scales[1];
            let x1 = f64::from(cx - p.ilon) * dlon2m;
            let y1 = f64::from(cy - p.ilat) * dlat2m;
            rad = (x1 * x1 + y1 * y1).sqrt();
        }
        (RawCoord::new(cx, cy), rad * 1.001 + 1.0)
    }

    pub fn intersects(&self, lon0: i32, lat0: i32, lon1: i32, lat1: i32) -> bool {
        if self.points.len() < 2 {
            return false;
        }
        let p0 = RawCoord::new(lon0, lat0);
        let p1 = RawCoord::new(lon1, lat1);
        let last = self.points.len() - 1;
        let mut p2 = self.points[if self.closed { last } else { 0 }];
        let start_i = if self.closed { 0 } else { 1 };
        for &p3 in &self.points[start_i..] {
            if !matches!(intersect_2d_segments(p0, p1, p2, p3), SegmentIntersection::Disjoint) {
                return true;
            }
            p2 = p3;
        }
        false
    }

    pub fn is_on_polyline(&self, px: i64, py: i64) -> bool {
        if self.points.len() < 2 {
            return false;
        }
        for w in self.points.windows(2) {
            if is_on_line(
                px,
                py,
                i64::from(w[0].ilon),
                i64::from(w[0].ilat),
                i64::from(w[1].ilon),
                i64::from(w[1].ilat),
            ) {
                return true;
            }
        }
        false
    }

    pub fn is_within(&self, px: i64, py: i64) -> bool {
        self.is_within_at_param(
            RawCoord::new(px as i32, py as i32),
            0,
            0,
            0,
            1,
        )
    }

    /// Exact winding-number point-in-polygon test at the rational point
    /// `p0 + (t_num / t_den) * (ux, uy)` using `i128` arithmetic (requires `t_den > 0`
    /// and `t_den <= 10^18`).
    fn is_within_at_param(
        &self,
        origin: RawCoord,
        ux: i128,
        uy: i128,
        t_num: i128,
        t_den: i128,
    ) -> bool {
        if self.points.len() < 2 {
            return false;
        }
        let qx = t_num * ux;
        let qy = t_num * uy;
        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut r0x = i128::from(first.ilon) - i128::from(origin.ilon);
        let mut r0y = i128::from(first.ilat) - i128::from(origin.ilat);
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let r1x = i128::from(pt.ilon) - i128::from(origin.ilon);
            let r1y = i128::from(pt.ilat) - i128::from(origin.ilat);

            let p0x = r0x * t_den;
            let p0y = r0y * t_den;
            let p1x = r1x * t_den;
            let p1y = r1y * t_den;

            // Cross product `(r1 - r0) x (q - p0)` has the same sign as `(p1 - p0) x (q - p0)`
            // since `t_den > 0`, while staying linear in `t_den` so `i128` never overflows.
            let dx = r1x - r0x;
            let dy = r1y - r0y;
            let cross = dx * (qy - p0y) - dy * (qx - p0x);
            if cross == 0 {
                let (min_x, max_x) = if p0x <= p1x { (p0x, p1x) } else { (p1x, p0x) };
                let (min_y, max_y) = if p0y <= p1y { (p0y, p1y) } else { (p1y, p0y) };
                if qx >= min_x && qx <= max_x && qy >= min_y && qy <= max_y {
                    return true;
                }
            }
            if p0y <= qy {
                if p1y > qy && cross > 0 {
                    wn += 1;
                }
            } else if p1y <= qy && cross < 0 {
                wn -= 1;
            }
            r0x = r1x;
            r0y = r1y;
        }
        wn != 0
    }

    pub fn distance_within_polygon(&self, lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> f64 {
        if self.points.len() < 2 {
            return 0.0;
        }
        let p1 = RawCoord::new(lon1, lat1);
        let p2 = RawCoord::new(lon2, lat2);
        if p1 == p2 {
            return 0.0;
        }

        let last = self.points.len() - 1;
        let mut prev_ep = self.points[if self.closed { last } else { 0 }];
        let start_i = if self.closed { 0 } else { 1 };

        if !self.closed {
            let mut dist = 0.0;
            for &ep2 in &self.points[start_i..] {
                let ep1 = prev_ep;
                prev_ep = ep2;
                if matches!(intersect_2d_segments(p1, p2, ep1, ep2), SegmentIntersection::Collinear) {
                    let d1 = distance(p1.ilon, p1.ilat, p2.ilon, p2.ilat);
                    let d2 = distance(ep1.ilon, ep1.ilat, ep2.ilon, ep2.ilat);
                    let d3 = distance(p1.ilon, p1.ilat, ep2.ilon, ep2.ilat);
                    let d4 = distance(ep1.ilon, ep1.ilat, p2.ilon, p2.ilat);
                    dist += d1.min(d2).min(d3).min(d4);
                }
            }
            return dist;
        }

        // Collect all exact rational split parameters along `p1 -> p2` so concave polygons
        // evaluate inside/outside intervals in true segment traversal order with zero rounding drift.
        let ux = i128::from(lon2) - i128::from(lon1);
        let uy = i128::from(lat2) - i128::from(lat1);

        let mut splits: Vec<(i128, i128)> = vec![(0, 1), (1, 1)];

        let push_reduced = |splits: &mut Vec<(i128, i128)>, num: i128, den: i128| {
            let n = num.clamp(0, den);
            let g = gcd_i128(n, den);
            splits.push((n / g, den / g));
        };

        let push_clamped_endpoint = |splits: &mut Vec<(i128, i128)>, pt: RawCoord| {
            let (num, den) = if ux != 0 {
                (i128::from(pt.ilon) - i128::from(lon1), ux)
            } else {
                (i128::from(pt.ilat) - i128::from(lat1), uy)
            };
            let (num, den) = if den > 0 { (num, den) } else { (-num, -den) };
            if num > 0 && num < den {
                push_reduced(splits, num, den);
            }
        };

        for &ep2 in &self.points[start_i..] {
            let ep1 = prev_ep;
            prev_ep = ep2;

            match intersect_2d_segments(p1, p2, ep1, ep2) {
                SegmentIntersection::Point { t_num, t_den } => {
                    push_reduced(&mut splits, t_num, t_den);
                }
                SegmentIntersection::Collinear => {
                    push_clamped_endpoint(&mut splits, ep1);
                    push_clamped_endpoint(&mut splits, ep2);
                }
                SegmentIntersection::Disjoint => {}
            }
        }

        splits.sort_by(|a, b| {
            let lhs = a.0.checked_mul(b.1);
            let rhs = b.0.checked_mul(a.1);
            match (lhs, rhs) {
                (Some(l), Some(r)) => l.cmp(&r),
                _ => (a.0 as f64 / a.1 as f64).total_cmp(&(b.0 as f64 / b.1 as f64)),
            }
        });

        let total_dist = distance(lon1, lat1, lon2, lat2);
        let mut inside_frac = 0.0;
        for w in splits.windows(2) {
            let (na, da) = w[0];
            let (nb, db) = w[1];
            let cmp = match (na.checked_mul(db), nb.checked_mul(da)) {
                (Some(l), Some(r)) => l.cmp(&r),
                _ => (na as f64 / da as f64).total_cmp(&(nb as f64 / db as f64)),
            };
            if !cmp.is_lt() {
                continue;
            }
            // Exact reduced rational midpoint `(na/da + nb/db) / 2`, quantized symmetrically
            // only if the reduced denominator would exceed the i128-safe threshold `10^18`.
            const MAX_EXACT_DEN: i128 = 1_000_000_000_000_000_000;
            let (m_num, m_den) = match (
                na.checked_mul(db).and_then(|x| nb.checked_mul(da).and_then(|y| x.checked_add(y))),
                da.checked_mul(db).and_then(|d| d.checked_mul(2)),
            ) {
                (Some(num), Some(den)) if den > 0 => {
                    let g = gcd_i128(num, den);
                    let (rn, rd) = (num / g, den / g);
                    if rd <= MAX_EXACT_DEN {
                        (rn, rd)
                    } else {
                        let scale: i128 = 1 << 40;
                        let t_mid = 0.5 * (na as f64 / da as f64 + nb as f64 / db as f64);
                        (((t_mid * scale as f64).round() as i128).clamp(0, scale), scale)
                    }
                }
                _ => {
                    let scale: i128 = 1 << 40;
                    let t_mid = 0.5 * (na as f64 / da as f64 + nb as f64 / db as f64);
                    (((t_mid * scale as f64).round() as i128).clamp(0, scale), scale)
                }
            };
            if self.is_within_at_param(p1, ux, uy, m_num, m_den) {
                inside_frac += nb as f64 / db as f64 - na as f64 / da as f64;
            }
        }
        inside_frac * total_dist
    }
}

fn gcd_i128(mut a: i128, mut b: i128) -> i128 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn is_on_line_i128(px: i128, py: i128, p0x: i128, p0y: i128, p1x: i128, p1y: i128) -> bool {
    let v10x = px - p0x;
    let v10y = py - p0y;
    let v12x = p1x - p0x;
    let v12y = p1y - p0y;
    if v10x * v12y != v10y * v12x {
        return false;
    }
    let (min_x, max_x) = if p0x <= p1x { (p0x, p1x) } else { (p1x, p0x) };
    let (min_y, max_y) = if p0y <= p1y { (p0y, p1y) } else { (p1y, p0y) };
    px >= min_x && px <= max_x && py >= min_y && py <= max_y
}

pub fn is_on_line(px: i64, py: i64, p0x: i64, p0y: i64, p1x: i64, p1y: i64) -> bool {
    is_on_line_i128(
        i128::from(px),
        i128::from(py),
        i128::from(p0x),
        i128::from(p0y),
        i128::from(p1x),
        i128::from(p1y),
    )
}

fn in_segment(p: RawCoord, s0: RawCoord, s1: RawCoord) -> bool {
    if s0.ilon != s1.ilon {
        (s0.ilon <= p.ilon && p.ilon <= s1.ilon) || (s0.ilon >= p.ilon && p.ilon >= s1.ilon)
    } else {
        (s0.ilat <= p.ilat && p.ilat <= s1.ilat) || (s0.ilat >= p.ilat && p.ilat >= s1.ilat)
    }
}

enum SegmentIntersection {
    Disjoint,
    Point {
        t_num: i128,
        t_den: i128,
    },
    Collinear,
}

fn intersect_2d_segments(
    s1p0: RawCoord,
    s1p1: RawCoord,
    s2p0: RawCoord,
    s2p1: RawCoord,
) -> SegmentIntersection {
    let ux = i128::from(s1p1.ilon) - i128::from(s1p0.ilon);
    let uy = i128::from(s1p1.ilat) - i128::from(s1p0.ilat);
    let vx = i128::from(s2p1.ilon) - i128::from(s2p0.ilon);
    let vy = i128::from(s2p1.ilat) - i128::from(s2p0.ilat);
    let wx = i128::from(s1p0.ilon) - i128::from(s2p0.ilon);
    let wy = i128::from(s1p0.ilat) - i128::from(s2p0.ilat);

    let d = ux * vy - uy * vx;
    if d == 0 {
        if ux * wy != uy * wx || vx * wy != vy * wx {
            return SegmentIntersection::Disjoint;
        }
        let du = ux == 0 && uy == 0;
        let dv = vx == 0 && vy == 0;
        if du && dv {
            return if wx == 0 && wy == 0 {
                SegmentIntersection::Point { t_num: 0, t_den: 1 }
            } else {
                SegmentIntersection::Disjoint
            };
        }
        if du {
            return if in_segment(s1p0, s2p0, s2p1) {
                SegmentIntersection::Point { t_num: 0, t_den: 1 }
            } else {
                SegmentIntersection::Disjoint
            };
        }
        if dv {
            return if in_segment(s2p0, s1p0, s1p1) {
                let (num, den) = if ux != 0 { (-wx, ux) } else { (-wy, uy) };
                let (t_num, t_den) = if den > 0 { (num, den) } else { (-num, -den) };
                SegmentIntersection::Point { t_num, t_den }
            } else {
                SegmentIntersection::Disjoint
            };
        }
        let (a0, a1, denom) = if vx != 0 {
            (wx, i128::from(s1p1.ilon) - i128::from(s2p0.ilon), vx)
        } else {
            (wy, i128::from(s1p1.ilat) - i128::from(s2p0.ilat), vy)
        };
        let (mut n0, mut n1, den) = if denom > 0 {
            (a0, a1, denom)
        } else {
            (-a0, -a1, -denom)
        };
        if n0 > n1 {
            std::mem::swap(&mut n0, &mut n1);
        }
        if n0 > den || n1 < 0 {
            return SegmentIntersection::Disjoint;
        }
        let lo = n0.max(0);
        let hi = n1.min(den);
        return if lo == hi {
            // Single shared endpoint
            let coord = if lo == 0 { s2p0 } else { s2p1 };
            let (num, d_s1) = if ux != 0 {
                (i128::from(coord.ilon) - i128::from(s1p0.ilon), ux)
            } else {
                (i128::from(coord.ilat) - i128::from(s1p0.ilat), uy)
            };
            let (t_num, t_den) = if d_s1 > 0 { (num, d_s1) } else { (-num, -d_s1) };
            SegmentIntersection::Point { t_num, t_den }
        } else {
            SegmentIntersection::Collinear
        };
    }

    let s_num = vx * wy - vy * wx;
    let t_num = ux * wy - uy * wx;
    let in_unit = |num: i128| {
        if d > 0 {
            num >= 0 && num <= d
        } else {
            num <= 0 && num >= d
        }
    };
    if !(in_unit(s_num) && in_unit(t_num)) {
        return SegmentIntersection::Disjoint;
    }
    let (tn, td) = if d > 0 { (s_num, d) } else { (-s_num, -d) };
    SegmentIntersection::Point {
        t_num: tn.clamp(0, td),
        t_den: td,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygon_winding_and_intersection() {
        let poly = NogoArea::polygon(
            "box",
            vec![
                RawCoord::new(188_000_000, 140_000_000),
                RawCoord::new(188_010_000, 140_000_000),
                RawCoord::new(188_010_000, 140_010_000),
                RawCoord::new(188_000_000, 140_010_000),
            ],
            true,
            None,
        );
        assert!(poly.contains_point(RawCoord::new(188_005_000, 140_005_000)));
        assert!(!poly.contains_point(RawCoord::new(188_020_000, 140_005_000)));
        assert!(poly.polygon.as_ref().unwrap().intersects(
            187_995_000,
            140_005_000,
            188_015_000,
            140_005_000
        ));
    }

    #[test]
    fn circle_distance_within() {
        let c = NogoArea::circle("c", RawCoord::new(188_000_000, 140_000_000), 100.0, Some(10.0));
        let d_full = distance(187_990_000, 140_000_000, 188_010_000, 140_000_000);
        let inside = c.distance_within_circle(187_990_000, 140_000_000, 188_010_000, 140_000_000, d_full);
        assert!((inside - 200.0).abs() < 2.0, "inside={inside}");
    }

    #[test]
    fn concave_polygon_distance_within_polygon_sorts_intersections() {
        // U-shaped concave polygon starting at the inner notch so edge order != segment order
        let base_x = 188_000_000;
        let base_y = 140_000_000;
        let u = NogoPolygon {
            points: vec![
                RawCoord::new(base_x + 7_000, base_y + 10_000),
                RawCoord::new(base_x + 7_000, base_y + 3_000),
                RawCoord::new(base_x + 3_000, base_y + 3_000),
                RawCoord::new(base_x + 3_000, base_y + 10_000),
                RawCoord::new(base_x, base_y + 10_000),
                RawCoord::new(base_x, base_y),
                RawCoord::new(base_x + 10_000, base_y),
                RawCoord::new(base_x + 10_000, base_y + 10_000),
            ],
            closed: true,
        };
        let d_left = distance(base_x, base_y + 6_000, base_x + 3_000, base_y + 6_000);
        let d_right = distance(base_x + 7_000, base_y + 6_000, base_x + 10_000, base_y + 6_000);
        let expected = d_left + d_right;

        let got_fwd = u.distance_within_polygon(
            base_x - 2_000,
            base_y + 6_000,
            base_x + 12_000,
            base_y + 6_000,
        );
        let got_rev = u.distance_within_polygon(
            base_x + 12_000,
            base_y + 6_000,
            base_x - 2_000,
            base_y + 6_000,
        );
        assert!(
            (got_fwd - expected).abs() < 1.0,
            "fwd={got_fwd}, expected={expected}"
        );
        assert!(
            (got_rev - expected).abs() < 1.0,
            "rev={got_rev}, expected={expected}"
        );
    }

    #[test]
    fn is_on_line_exact_i128_avoids_f64_rounding() {
        // Large collinear coordinates where f64 loses precision near a 1-unit offset
        assert!(is_on_line(500_000_001, 500_000_001, 0, 0, 1_000_000_002, 1_000_000_002));
        assert!(!is_on_line(500_000_001, 500_000_002, 0, 0, 1_000_000_002, 1_000_000_002));
        assert!(is_on_line(0, 0, 0, 0, 0, 0));
        assert!(!is_on_line(1, 0, 0, 0, 0, 0));
    }

    #[test]
    fn skinny_triangle_distance_within_polygon_is_direction_symmetric() {
        let base_x = 188_000_000;
        let base_y = 140_000_000;
        let tri = NogoPolygon {
            points: vec![
                RawCoord::new(base_x, base_y),
                RawCoord::new(base_x + 100_000, base_y + 1_000),
                RawCoord::new(base_x, base_y - 1),
            ],
            closed: true,
        };
        let d_fwd = tri.distance_within_polygon(
            base_x - 50,
            base_y - 1,
            base_x + 100_050,
            base_y + 1_000,
        );
        let d_rev = tri.distance_within_polygon(
            base_x + 100_050,
            base_y + 1_000,
            base_x - 50,
            base_y - 1,
        );
        assert!(d_fwd > 0.0, "expected positive interior length, got {d_fwd}");
        assert!(
            (d_fwd - d_rev).abs() < 1e-6,
            "forward ({d_fwd}) and reverse ({d_rev}) polygon distances must match"
        );
    }
}

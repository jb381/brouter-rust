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
            if intersect_2d_segments(p0, p1, p2, p3) > 0 {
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
        if self.points.len() < 2 {
            return false;
        }
        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut p0x = i64::from(first.ilon);
        let mut p0y = i64::from(first.ilat);
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let p1x = i64::from(pt.ilon);
            let p1y = i64::from(pt.ilat);

            if is_on_line(px, py, p0x, p0y, p1x, p1y) {
                return true;
            }
            let cross = (i128::from(p1x) - i128::from(p0x)) * (i128::from(py) - i128::from(p0y))
                - (i128::from(px) - i128::from(p0x)) * (i128::from(p1y) - i128::from(p0y));
            if p0y <= py {
                if p1y > py && cross > 0 {
                    wn += 1;
                }
            } else if p1y <= py && cross < 0 {
                wn -= 1;
            }
            p0x = p1x;
            p0y = p1y;
        }
        wn != 0
    }

    fn is_within_doubled(&self, x2: i128, y2: i128) -> bool {
        if self.points.len() < 2 {
            return false;
        }
        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut p0x = i128::from(first.ilon) * 2;
        let mut p0y = i128::from(first.ilat) * 2;
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let p1x = i128::from(pt.ilon) * 2;
            let p1y = i128::from(pt.ilat) * 2;

            if is_on_line_i128(x2, y2, p0x, p0y, p1x, p1y) {
                return true;
            }
            let cross = (p1x - p0x) * (y2 - p0y) - (x2 - p0x) * (p1y - p0y);
            if p0y <= y2 {
                if p1y > y2 && cross > 0 {
                    wn += 1;
                }
            } else if p1y <= y2 && cross < 0 {
                wn -= 1;
            }
            p0x = p1x;
            p0y = p1y;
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
                if intersect_2d_segments(p1, p2, ep1, ep2) == 2 {
                    let d1 = distance(p1.ilon, p1.ilat, p2.ilon, p2.ilat);
                    let d2 = distance(ep1.ilon, ep1.ilat, ep2.ilon, ep2.ilat);
                    let d3 = distance(p1.ilon, p1.ilat, ep2.ilon, ep2.ilat);
                    let d4 = distance(ep1.ilon, ep1.ilat, p2.ilon, p2.ilat);
                    dist += d1.min(d2).min(d3).min(d4);
                }
            }
            return dist;
        }

        // Collect all split parameters along segment p1 -> p2 so concave polygons
        // evaluate inside/outside intervals in true segment traversal order.
        let ux = i128::from(lon2) - i128::from(lon1);
        let uy = i128::from(lat2) - i128::from(lat1);
        let seg_x_diff = -ux;
        let seg_y_diff = -uy;
        let d_seg = i128::from(lon1) * i128::from(lat2) - i128::from(lon2) * i128::from(lat1);

        let mut splits: Vec<(i128, i128, RawCoord)> = Vec::new();
        splits.push((0, 1, p1));
        splits.push((1, 1, p2));

        let push_clamped_endpoint = |splits: &mut Vec<(i128, i128, RawCoord)>, pt: RawCoord| {
            let (num, den) = if ux != 0 {
                (i128::from(pt.ilon) - i128::from(lon1), ux)
            } else {
                (i128::from(pt.ilat) - i128::from(lat1), uy)
            };
            let (num, den) = if den > 0 { (num, den) } else { (-num, -den) };
            if num > 0 && num < den {
                splits.push((num, den, pt));
            }
        };

        for &ep2 in &self.points[start_i..] {
            let ep1 = prev_ep;
            prev_ep = ep2;

            let kind = intersect_2d_segments(p1, p2, ep1, ep2);
            if kind == 1 {
                let xdiff_edge = i128::from(ep1.ilon) - i128::from(ep2.ilon);
                let ydiff_edge = i128::from(ep1.ilat) - i128::from(ep2.ilat);
                let div = seg_x_diff * ydiff_edge - xdiff_edge * seg_y_diff;
                if div != 0 {
                    let d_edge = i128::from(ep1.ilon) * i128::from(ep2.ilat)
                        - i128::from(ep2.ilon) * i128::from(ep1.ilat);
                    let inter = RawCoord::new(
                        ((d_seg * xdiff_edge - d_edge * seg_x_diff) / div) as i32,
                        ((d_seg * ydiff_edge - d_edge * seg_y_diff) / div) as i32,
                    );
                    let vx = i128::from(ep2.ilon) - i128::from(ep1.ilon);
                    let vy = i128::from(ep2.ilat) - i128::from(ep1.ilat);
                    let wx = i128::from(lon1) - i128::from(ep1.ilon);
                    let wy = i128::from(lat1) - i128::from(ep1.ilat);
                    let d = ux * vy - uy * vx;
                    let s_num = vx * wy - vy * wx;
                    let (t_num, t_den) = if d > 0 { (s_num, d) } else { (-s_num, -d) };
                    splits.push((t_num.clamp(0, t_den), t_den, inter));
                }
            } else if kind == 2 {
                push_clamped_endpoint(&mut splits, ep1);
                push_clamped_endpoint(&mut splits, ep2);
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

        let mut dist = 0.0;
        for w in splits.windows(2) {
            let a = w[0].2;
            let b = w[1].2;
            if a == b {
                continue;
            }
            let mid_x2 = i128::from(a.ilon) + i128::from(b.ilon);
            let mid_y2 = i128::from(a.ilat) + i128::from(b.ilat);
            if self.is_within_doubled(mid_x2, mid_y2) {
                dist += distance(a.ilon, a.ilat, b.ilon, b.ilat);
            }
        }
        dist
    }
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

/// Returns 0 = disjoint, 1 = unique intersection, 2 = collinear overlap.
fn intersect_2d_segments(s1p0: RawCoord, s1p1: RawCoord, s2p0: RawCoord, s2p1: RawCoord) -> i32 {
    let ux = i128::from(s1p1.ilon) - i128::from(s1p0.ilon);
    let uy = i128::from(s1p1.ilat) - i128::from(s1p0.ilat);
    let vx = i128::from(s2p1.ilon) - i128::from(s2p0.ilon);
    let vy = i128::from(s2p1.ilat) - i128::from(s2p0.ilat);
    let wx = i128::from(s1p0.ilon) - i128::from(s2p0.ilon);
    let wy = i128::from(s1p0.ilat) - i128::from(s2p0.ilat);

    let d = ux * vy - uy * vx;
    if d == 0 {
        if ux * wy != uy * wx || vx * wy != vy * wx {
            return 0;
        }
        let du = ux == 0 && uy == 0;
        let dv = vx == 0 && vy == 0;
        if du && dv {
            return if wx == 0 && wy == 0 { 1 } else { 0 };
        }
        if du {
            return if in_segment(s1p0, s2p0, s2p1) { 1 } else { 0 };
        }
        if dv {
            return if in_segment(s2p0, s1p0, s1p1) { 1 } else { 0 };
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
            return 0;
        }
        let lo = n0.max(0);
        let hi = n1.min(den);
        return if lo == hi { 1 } else { 2 };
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
    if in_unit(s_num) && in_unit(t_num) { 1 } else { 0 }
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
}

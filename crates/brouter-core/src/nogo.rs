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
        for i in start_i..=last {
            let p3 = self.points[i];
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

        for i in start_i..=last {
            let p1x = i64::from(self.points[i].ilon);
            let p1y = i64::from(self.points[i].ilat);

            if is_on_line(px, py, p0x, p0y, p1x, p1y) {
                return true;
            }
            if p0y <= py {
                if p1y > py && (p1x - p0x) * (py - p0y) - (px - p0x) * (p1y - p0y) > 0 {
                    wn += 1;
                }
            } else if p1y <= py && (p1x - p0x) * (py - p0y) - (px - p0x) * (p1y - p0y) < 0 {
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
        let mut dist = 0.0;
        let p1 = RawCoord::new(lon1, lat1);
        let p2 = RawCoord::new(lon2, lat2);
        let mut prev_inter: Option<RawCoord> =
            if self.is_within(i64::from(lon1), i64::from(lat1)) {
                Some(p1)
            } else {
                None
            };

        let last = self.points.len() - 1;
        let mut j = if self.closed { last } else { 0 };
        let start_i = if self.closed { 0 } else { 1 };

        for i in start_i..=last {
            let ep1 = self.points[j];
            let ep2 = self.points[i];
            j = i;

            let kind = intersect_2d_segments(p1, p2, ep1, ep2);
            if self.closed && kind == 1 {
                let xdiff_seg = i64::from(lon1 - lon2);
                let xdiff_edge = i64::from(ep1.ilon - ep2.ilon);
                let ydiff_seg = i64::from(lat1 - lat2);
                let ydiff_edge = i64::from(ep1.ilat - ep2.ilat);
                let div = xdiff_seg * ydiff_edge - xdiff_edge * ydiff_seg;
                if div != 0 {
                    let d_seg = i64::from(lon1) * i64::from(lat2) - i64::from(lon2) * i64::from(lat1);
                    let d_edge =
                        i64::from(ep1.ilon) * i64::from(ep2.ilat) - i64::from(ep2.ilon) * i64::from(ep1.ilat);
                    let inter = RawCoord::new(
                        ((i128::from(d_seg) * i128::from(xdiff_edge)
                            - i128::from(d_edge) * i128::from(xdiff_seg))
                            / i128::from(div)) as i32,
                        ((i128::from(d_seg) * i128::from(ydiff_edge)
                            - i128::from(d_edge) * i128::from(ydiff_seg))
                            / i128::from(div)) as i32,
                    );
                    if let Some(prev) = prev_inter {
                        if self.is_within(
                            i64::from((inter.ilon + prev.ilon) >> 1),
                            i64::from((inter.ilat + prev.ilat) >> 1),
                        ) {
                            dist += distance(prev.ilon, prev.ilat, inter.ilon, inter.ilat);
                        }
                    }
                    prev_inter = Some(inter);
                }
            } else if kind == 2 {
                let d1 = distance(p1.ilon, p1.ilat, p2.ilon, p2.ilat);
                let d2 = distance(ep1.ilon, ep1.ilat, ep2.ilon, ep2.ilat);
                let d3 = distance(p1.ilon, p1.ilat, ep2.ilon, ep2.ilat);
                let d4 = distance(ep1.ilon, ep1.ilat, p2.ilon, p2.ilat);
                dist += d1.min(d2).min(d3).min(d4);
                prev_inter = None;
            }
        }

        if let Some(prev) = prev_inter {
            if self.is_within(i64::from(lon2), i64::from(lat2)) {
                dist += distance(prev.ilon, prev.ilat, lon2, lat2);
            }
        }
        dist
    }
}

pub fn is_on_line(px: i64, py: i64, p0x: i64, p0y: i64, p1x: i64, p1y: i64) -> bool {
    let v10x = (px - p0x) as f64;
    let v10y = (py - p0y) as f64;
    let v12x = (p1x - p0x) as f64;
    let v12y = (p1y - p0y) as f64;
    if v10x == 0.0 {
        if v10y == 0.0 {
            return true;
        }
        if v12x != 0.0 {
            return false;
        }
        return (v12y / v10y) >= 1.0;
    }
    if v10y == 0.0 {
        if v12y != 0.0 {
            return false;
        }
        return (v12x / v10x) >= 1.0;
    }
    let kx = v12x / v10x;
    kx >= 1.0 && kx == (v12y / v10y)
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
    let ux = i64::from(s1p1.ilon - s1p0.ilon);
    let uy = i64::from(s1p1.ilat - s1p0.ilat);
    let vx = i64::from(s2p1.ilon - s2p0.ilon);
    let vy = i64::from(s2p1.ilat - s2p0.ilat);
    let wx = i64::from(s1p0.ilon - s2p0.ilon);
    let wy = i64::from(s1p0.ilat - s2p0.ilat);

    let d = (ux * vy - uy * vx) as f64;
    if d == 0.0 {
        if (ux * wy - uy * wx) != 0 || (vx * wy - vy * wx) != 0 {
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
        let w2x = i64::from(s1p1.ilon - s2p0.ilon);
        let w2y = i64::from(s1p1.ilat - s2p0.ilat);
        let (mut t0, mut t1) = if vx != 0 {
            (wx as f64 / vx as f64, w2x as f64 / vx as f64)
        } else {
            (wy as f64 / vy as f64, w2y as f64 / vy as f64)
        };
        if t0 > t1 {
            std::mem::swap(&mut t0, &mut t1);
        }
        if t0 > 1.0 || t1 < 0.0 {
            return 0;
        }
        t0 = t0.max(0.0);
        t1 = t1.min(1.0);
        return if t0 == t1 { 1 } else { 2 };
    }

    let si = (vx * wy - vy * wx) as f64 / d;
    if !(0.0..=1.0).contains(&si) {
        return 0;
    }
    let ti = (ux * wy - uy * wx) as f64 / d;
    if (0.0..=1.0).contains(&ti) { 1 } else { 0 }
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
}

//! Nogo circles, polylines, and closed polygons matching `OsmNodeNamed` & `OsmNogoPolygon`.

use brouter_util::{RawCoord, SegmentGeo, difference, distance, lon_lat_to_meter_scales, midpoint};

/// Maximum segment latitude span (in micro-degrees, ~11 km) for which `circle_bbox_short`
/// is provably conservative. Segments taller than this bypass the circle-lon AABB and grid.
pub(crate) const SHORT_SEG_MAX_LAT_SPAN: i64 = 100_000;

/// Axis-aligned integer bounding box in BRouter micro-degree coordinates (`i64` to avoid overflow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BBoxI64 {
    pub min_lon: i64,
    pub min_lat: i64,
    pub max_lon: i64,
    pub max_lat: i64,
}

impl BBoxI64 {
    /// Unbounded box spanning the entire `i32` coordinate space.
    pub const UNBOUNDED: Self = Self {
        min_lon: i32::MIN as i64,
        min_lat: i32::MIN as i64,
        max_lon: i32::MAX as i64,
        max_lat: i32::MAX as i64,
    };

    #[inline]
    pub const fn from_segment(lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> Self {
        let (min_lon, max_lon) = if lon1 <= lon2 {
            (lon1 as i64, lon2 as i64)
        } else {
            (lon2 as i64, lon1 as i64)
        };
        let (min_lat, max_lat) = if lat1 <= lat2 {
            (lat1 as i64, lat2 as i64)
        } else {
            (lat2 as i64, lat1 as i64)
        };
        Self {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }

    #[inline]
    pub const fn overlaps(self, other: Self) -> bool {
        self.min_lon <= other.max_lon
            && self.max_lon >= other.min_lon
            && self.min_lat <= other.max_lat
            && self.max_lat >= other.min_lat
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self {
            min_lon: if self.min_lon < other.min_lon {
                self.min_lon
            } else {
                other.min_lon
            },
            min_lat: if self.min_lat < other.min_lat {
                self.min_lat
            } else {
                other.min_lat
            },
            max_lon: if self.max_lon > other.max_lon {
                self.max_lon
            } else {
                other.max_lon
            },
            max_lat: if self.max_lat > other.max_lat {
                self.max_lat
            } else {
                other.max_lat
            },
        }
    }

    #[inline]
    pub const fn width(self) -> i64 {
        self.max_lon - self.min_lon
    }

    #[inline]
    pub const fn height(self) -> i64 {
        self.max_lat - self.min_lat
    }
}

/// Conservative integer bounding box classification for a circular nogo under valid WGS84 segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CircleBBox {
    /// Non-positive finite or `-inf` radius: `SegmentGeo::project_point(_, r, false)` always rejects.
    Empty,
    /// `NaN`, `+inf`, or planet-spanning radius: must never be skipped by integer AABB.
    Unbounded,
    /// Provably conservative AABB for every segment with `lat1, lat2 in 0..=180_000_000`.
    Bounded(BBoxI64),
}

/// Computes a provably conservative integer AABB for a circle `(center, radius)` covering all
/// valid WGS84 segments (`0 <= lat <= 180_000_000`) with `|lat2 - lat1| <= SHORT_SEG_MAX_LAT_SPAN`.
///
/// The latitude bounds `[min_lat, max_lat]` are globally conservative for *all* segment lengths
/// because `MIN_DLAT2M` lower-bounds `SCALE_CACHE` everywhere. The longitude bounds use the
/// worst-case `dlon2m` across all possible segment midpoints within `SHORT_SEG_MAX_LAT_SPAN / 2`
/// of `[min_lat, max_lat]`.
pub(crate) fn circle_bbox_short(center: RawCoord, radius: f64) -> CircleBBox {
    if radius.is_nan() || radius == f64::INFINITY {
        return CircleBBox::Unbounded;
    }
    if radius <= 0.0 {
        return CircleBBox::Empty;
    }

    // Global minimum `dlat2m` across all 1800 SCALE_CACHE buckets is ~0.11056724 (equator).
    const MIN_DLAT2M: f64 = 0.1105;
    let pad_lat_f = ((radius * (1.0 + 1e-12)) / MIN_DLAT2M).ceil() + 1.0;
    if !pad_lat_f.is_finite() || pad_lat_f >= 180_000_000.0 {
        return CircleBBox::Unbounded;
    }
    let pad_lat = pad_lat_f as i64;
    let min_lat = i64::from(center.ilat) - pad_lat;
    let max_lat = i64::from(center.ilat) + pad_lat;

    // If the latitude band lies completely outside valid WGS84 [0, 180_000_000], no valid
    // segment can overlap it on latitude; keep lon unbounded to avoid any scale assumptions.
    if max_lat < 0 || min_lat > 180_000_000 {
        return CircleBBox::Bounded(BBoxI64 {
            min_lon: i32::MIN as i64,
            max_lon: i32::MAX as i64,
            min_lat,
            max_lat,
        });
    }

    // Any valid WGS84 segment with height <= SHORT_SEG_MAX_LAT_SPAN overlapping [min_lat, max_lat]
    // has midpoint `(lat1 + lat2) >> 1` inside `[mid_lo, mid_hi]`. Because `dlon2m(lat)` is
    // unimodal, its minimum on `[mid_lo, mid_hi]` is attained at one of the two endpoints.
    let half_span = SHORT_SEG_MAX_LAT_SPAN / 2;
    let mid_lo = (min_lat - half_span).clamp(0, 180_000_000) as i32;
    let mid_hi = (max_lat + half_span).clamp(0, 180_000_000) as i32;
    let kx_worst = lon_lat_to_meter_scales(mid_lo)[0].min(lon_lat_to_meter_scales(mid_hi)[0]);

    let pad_lon_f = ((radius * (1.0 + 1e-12)) / kx_worst).ceil() + 1.0;
    let (min_lon, max_lon) = if !pad_lon_f.is_finite() || pad_lon_f >= 360_000_000.0 {
        (i32::MIN as i64, i32::MAX as i64)
    } else {
        let pad_lon = pad_lon_f as i64;
        (i64::from(center.ilon) - pad_lon, i64::from(center.ilon) + pad_lon)
    };

    CircleBBox::Bounded(BBoxI64 {
        min_lon,
        min_lat,
        max_lon,
        max_lat,
    })
}

/// Bit-exact predicate equivalent to `seg.project_point(target, max_radius, false).is_some()`
/// for `seg.d > 0.0`, skipping the unused projection point/way-fraction divisions.
#[inline]
pub(crate) fn segment_hits_circle(seg: &SegmentGeo, target: RawCoord, max_radius: f64) -> bool {
    let x1 = difference(seg.p1.ilon, target.ilon) * seg.dlon2m;
    let y1 = difference(seg.p1.ilat, target.ilat) * seg.dlat2m;
    let x2 = difference(seg.p2.ilon, target.ilon) * seg.dlon2m;
    let y2 = difference(seg.p2.ilat, target.ilat) * seg.dlat2m;
    let r12 = x1 * x1 + y1 * y1;
    let r22 = x2 * x2 + y2 * y2;
    let d = seg.d();
    let perp = if r12 < r22 {
        (y1 * seg.dx - x1 * seg.dy).abs() / d
    } else {
        (y2 * seg.dx - x2 * seg.dy).abs() / d
    };
    if perp >= max_radius {
        return false;
    }
    let mut s1 = x1 * seg.dx + y1 * seg.dy;
    let mut s2 = x2 * seg.dx + y2 * seg.dy;
    if s1 < 0.0 {
        s1 = -s1;
        s2 = -s2;
    }
    if s2 > 0.0 {
        let endpoint_r = (if s1 < s2 { r12 } else { r22 }).sqrt();
        if endpoint_r > max_radius {
            return false;
        }
    }
    true
}

/// Fused circle hit test + interior length for an un-truncated segment (`!shortest_match`),
/// reusing `seg.dx`, `seg.dy`, `x1`, `y1`, `r12`, and `s1` with exact bit-for-bit parity.
#[inline]
pub(crate) fn eval_soft_circle_geo(
    seg: &SegmentGeo,
    target: RawCoord,
    radius: f64,
) -> Option<f64> {
    let x1 = difference(seg.p1.ilon, target.ilon) * seg.dlon2m;
    let y1 = difference(seg.p1.ilat, target.ilat) * seg.dlat2m;
    let x2 = difference(seg.p2.ilon, target.ilon) * seg.dlon2m;
    let y2 = difference(seg.p2.ilat, target.ilat) * seg.dlat2m;
    let r12 = x1 * x1 + y1 * y1;
    let r22 = x2 * x2 + y2 * y2;
    let d = seg.d();
    let perp = if r12 < r22 {
        (y1 * seg.dx - x1 * seg.dy).abs() / d
    } else {
        (y2 * seg.dx - x2 * seg.dy).abs() / d
    };
    if perp >= radius {
        return None;
    }
    let s1_raw = x1 * seg.dx + y1 * seg.dy;
    let mut s1 = s1_raw;
    let mut s2 = x2 * seg.dx + y2 * seg.dy;
    if s1 < 0.0 {
        s1 = -s1;
        s2 = -s2;
    }
    if s2 > 0.0 {
        let endpoint_r = (if s1 < s2 { r12 } else { r22 }).sqrt();
        if endpoint_r > radius {
            return None;
        }
    }
    let a = seg.dx * seg.dx + seg.dy * seg.dy;
    if a == 0.0 {
        return Some(0.0);
    }
    let b = 2.0 * s1_raw;
    let c = r12 - radius * radius;
    let disc = b * b - 4.0 * a * c;
    if disc <= 0.0 {
        return Some(0.0);
    }
    let sqrt_disc = disc.sqrt();
    let t1 = ((-b - sqrt_disc) / (2.0 * a)).clamp(0.0, 1.0);
    let t2 = ((-b + sqrt_disc) / (2.0 * a)).clamp(0.0, 1.0);
    Some((t2 - t1).max(0.0) * d)
}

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
    pub fn circle(
        name: impl Into<String>,
        center: RawCoord,
        radius: f64,
        weight: Option<f64>,
    ) -> Self {
        Self {
            name: name.into(),
            center,
            radius,
            weight,
            polygon: None,
        }
    }

    pub fn polygon(
        name: impl Into<String>,
        points: Vec<RawCoord>,
        closed: bool,
        weight: Option<f64>,
    ) -> Self {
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
            Some(poly) if poly.closed => {
                poly.is_within(i64::from(coord.ilon), i64::from(coord.ilat))
            }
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
        let [lon2m, lat2m] = lon_lat_to_meter_scales(midpoint(lat1, lat2));
        let dx = difference(lon2, lon1) * lon2m;
        let dy = difference(lat2, lat1) * lat2m;
        let x1 = difference(lon1, self.center.ilon) * lon2m;
        let y1 = difference(lat1, self.center.ilat) * lat2m;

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
    /// Exact integer vertex AABB of this polygon/polyline, or `None` if fewer than 2 vertices.
    pub(crate) fn vertex_bbox(&self) -> Option<BBoxI64> {
        if self.points.len() < 2 {
            return None;
        }
        let mut min_lon = i32::MAX;
        let mut max_lon = i32::MIN;
        let mut min_lat = i32::MAX;
        let mut max_lat = i32::MIN;
        for &p in &self.points {
            min_lon = min_lon.min(p.ilon);
            max_lon = max_lon.max(p.ilon);
            min_lat = min_lat.min(p.ilat);
            max_lat = max_lat.max(p.ilat);
        }
        Some(BBoxI64 {
            min_lon: i64::from(min_lon),
            min_lat: i64::from(min_lat),
            max_lon: i64::from(max_lon),
            max_lat: i64::from(max_lat),
        })
    }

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
                let x1 = difference(cx, p.ilon) * dlon2m;
                let y1 = difference(cy, p.ilat) * dlat2m;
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
            cx += (dd * difference(p.ilon, cx) + 0.5) as i32;
            cy += (dd * difference(p.ilat, cy) + 0.5) as i32;
            let scales = lon_lat_to_meter_scales(cy);
            dlon2m = scales[0];
            dlat2m = scales[1];
            let x1 = difference(cx, p.ilon) * dlon2m;
            let y1 = difference(cy, p.ilat) * dlat2m;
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
        let (s_min_x, s_max_x) = if lon0 <= lon1 { (lon0, lon1) } else { (lon1, lon0) };
        let (s_min_y, s_max_y) = if lat0 <= lat1 { (lat0, lat1) } else { (lat1, lat0) };
        let last = self.points.len() - 1;
        let mut p2 = self.points[if self.closed { last } else { 0 }];
        let start_i = if self.closed { 0 } else { 1 };
        for &p3 in &self.points[start_i..] {
            let (e_min_x, e_max_x) = if p2.ilon <= p3.ilon {
                (p2.ilon, p3.ilon)
            } else {
                (p3.ilon, p2.ilon)
            };
            let (e_min_y, e_max_y) = if p2.ilat <= p3.ilat {
                (p2.ilat, p3.ilat)
            } else {
                (p3.ilat, p2.ilat)
            };
            if e_max_x >= s_min_x
                && e_min_x <= s_max_x
                && e_max_y >= s_min_y
                && e_min_y <= s_max_y
                && !matches!(
                    intersect_2d_segments(p0, p1, p2, p3),
                    SegmentIntersection::Disjoint
                )
            {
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
        let ox = i64::from(px as i32);
        let oy = i64::from(py as i32);
        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut r0x = i64::from(first.ilon) - ox;
        let mut r0y = i64::from(first.ilat) - oy;
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let r1x = i64::from(pt.ilon) - ox;
            let r1y = i64::from(pt.ilat) - oy;

            // Edges strictly above or below y = 0 can neither contain the query nor cross the ray.
            if (r0y > 0 && r1y > 0) || (r0y < 0 && r1y < 0) {
                r0x = r1x;
                r0y = r1y;
                continue;
            }

            // Edges strictly right of x = 0 cross the +x ray cleanly without multiplication.
            if r0x > 0 && r1x > 0 {
                if r0y <= 0 && r1y > 0 {
                    wn += 1;
                } else if r0y > 0 && r1y <= 0 {
                    wn -= 1;
                }
                r0x = r1x;
                r0y = r1y;
                continue;
            }

            // Edges strictly left of x = 0 cannot contain origin and never cross the +x ray.
            if r0x < 0 && r1x < 0 {
                r0x = r1x;
                r0y = r1y;
                continue;
            }

            // Cross product (r1 - r0) x (-r0) simplifies to r1y * r0x - r1x * r0y.
            let max_or = r0x.unsigned_abs()
                | r0y.unsigned_abs()
                | r1x.unsigned_abs()
                | r1y.unsigned_abs();
            let cross_sign: i8 = if max_or <= i32::MAX as u64 {
                let cross = r1y * r0x - r1x * r0y;
                if cross == 0 {
                    0
                } else if cross > 0 {
                    1
                } else {
                    -1
                }
            } else {
                let cross = i128::from(r1y) * i128::from(r0x) - i128::from(r1x) * i128::from(r0y);
                if cross == 0 {
                    0
                } else if cross > 0 {
                    1
                } else {
                    -1
                }
            };

            if cross_sign == 0 {
                let (min_x, max_x) = if r0x <= r1x { (r0x, r1x) } else { (r1x, r0x) };
                let (min_y, max_y) = if r0y <= r1y { (r0y, r1y) } else { (r1y, r0y) };
                if min_x <= 0 && 0 <= max_x && min_y <= 0 && 0 <= max_y {
                    return true;
                }
            }
            if r0y <= 0 {
                if r1y > 0 && cross_sign > 0 {
                    wn += 1;
                }
            } else if r1y <= 0 && cross_sign < 0 {
                wn -= 1;
            }

            r0x = r1x;
            r0y = r1y;
        }
        wn != 0
    }

    /// Exact winding-number point-in-polygon test at the rational point
    /// `origin + (t_num / t_den) * (ux, uy)` with an `i64` fast path and `i128` fallback
    /// (requires `t_den > 0`, `0 <= t_num <= t_den`, and `t_den <= 10^18`).
    #[allow(clippy::too_many_arguments)]
    fn is_within_at_param_bounded(
        &self,
        origin: RawCoord,
        ux: i128,
        uy: i128,
        t_num: i128,
        t_den: i128,
        poly_span: i64,
        max_r: i64,
    ) -> bool {
        if self.points.len() < 2 {
            return false;
        }
        if t_num == 0 {
            return self.is_within(i64::from(origin.ilon), i64::from(origin.ilat));
        }

        if t_den > 0
            && t_den <= i128::from(i64::MAX)
            && t_num >= 0
            && t_num <= t_den
            && ux.unsigned_abs() <= i64::MAX as u128
            && uy.unsigned_abs() <= i64::MAX as u128
        {
            let ux64 = ux as i64;
            let uy64 = uy as i64;
            let max_u = ux64.abs().max(uy64.abs());
            let td64 = t_den as i64;
            let safe_i64 = max_u
                .checked_add(max_r)
                .and_then(|s| s.checked_mul(td64))
                .is_some_and(|bound| {
                    bound <= i64::MAX / 2
                        && poly_span
                            .checked_mul(bound)
                            .is_some_and(|p| p <= i64::MAX / 2)
                });
            if safe_i64 {
                return self.is_within_at_param_i64(origin, ux64, uy64, t_num as i64, td64);
            }
        }

        self.is_within_at_param_i128(origin, ux, uy, t_num, t_den)
    }

    fn is_within_at_param_i64(
        &self,
        origin: RawCoord,
        ux: i64,
        uy: i64,
        t_num: i64,
        t_den: i64,
    ) -> bool {
        let ox = i64::from(origin.ilon);
        let oy = i64::from(origin.ilat);
        let qx = t_num * ux;
        let qy = t_num * uy;
        let abs_y_hi = oy + qy.div_euclid(t_den);
        let abs_y_lo = abs_y_hi + i64::from(qy.rem_euclid(t_den) != 0);
        let abs_x_hi = ox + qx.div_euclid(t_den);
        let abs_x_lo = abs_x_hi + i64::from(qx.rem_euclid(t_den) != 0);

        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut x0 = i64::from(first.ilon);
        let mut y0 = i64::from(first.ilat);
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let x1 = i64::from(pt.ilon);
            let y1 = i64::from(pt.ilat);

            if (y0 > abs_y_hi && y1 > abs_y_hi) || (y0 < abs_y_lo && y1 < abs_y_lo) {
                x0 = x1;
                y0 = y1;
                continue;
            }
            if x0 > abs_x_hi && x1 > abs_x_hi {
                if y0 <= abs_y_hi && y1 > abs_y_hi {
                    wn += 1;
                } else if y0 > abs_y_hi && y1 <= abs_y_hi {
                    wn -= 1;
                }
                x0 = x1;
                y0 = y1;
                continue;
            }
            if x0 < abs_x_lo && x1 < abs_x_lo {
                x0 = x1;
                y0 = y1;
                continue;
            }

            let r0x = x0 - ox;
            let r0y = y0 - oy;
            let r1x = x1 - ox;
            let r1y = y1 - oy;
            let p0x = r0x * t_den;
            let p0y = r0y * t_den;
            let p1x = r1x * t_den;
            let p1y = r1y * t_den;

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
            x0 = x1;
            y0 = y1;
        }
        wn != 0
    }

    #[cold]
    fn is_within_at_param_i128(
        &self,
        origin: RawCoord,
        ux: i128,
        uy: i128,
        t_num: i128,
        t_den: i128,
    ) -> bool {
        let ox = i128::from(origin.ilon);
        let oy = i128::from(origin.ilat);
        let qx = t_num * ux;
        let qy = t_num * uy;
        let abs_y_hi = (oy + qy.div_euclid(t_den)) as i64;
        let abs_y_lo = abs_y_hi + i64::from(qy.rem_euclid(t_den) != 0);
        let abs_x_hi = (ox + qx.div_euclid(t_den)) as i64;
        let abs_x_lo = abs_x_hi + i64::from(qx.rem_euclid(t_den) != 0);

        let mut wn = 0i32;
        let last = self.points.len() - 1;
        let first = self.points[if self.closed { last } else { 0 }];
        let mut x0 = i64::from(first.ilon);
        let mut y0 = i64::from(first.ilat);
        let start_i = if self.closed { 0 } else { 1 };

        for &pt in &self.points[start_i..] {
            let x1 = i64::from(pt.ilon);
            let y1 = i64::from(pt.ilat);

            if (y0 > abs_y_hi && y1 > abs_y_hi) || (y0 < abs_y_lo && y1 < abs_y_lo) {
                x0 = x1;
                y0 = y1;
                continue;
            }
            if x0 > abs_x_hi && x1 > abs_x_hi {
                if y0 <= abs_y_hi && y1 > abs_y_hi {
                    wn += 1;
                } else if y0 > abs_y_hi && y1 <= abs_y_hi {
                    wn -= 1;
                }
                x0 = x1;
                y0 = y1;
                continue;
            }
            if x0 < abs_x_lo && x1 < abs_x_lo {
                x0 = x1;
                y0 = y1;
                continue;
            }

            let r0x = i128::from(x0) - ox;
            let r0y = i128::from(y0) - oy;
            let r1x = i128::from(x1) - ox;
            let r1y = i128::from(y1) - oy;
            let p0x = r0x * t_den;
            let p0y = r0y * t_den;
            let p1x = r1x * t_den;
            let p1y = r1y * t_den;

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
            x0 = x1;
            y0 = y1;
        }
        wn != 0
    }

    /// Single-pass intersection + interior length evaluation for a closed polygon, reusing
    /// `splits` so the hot routing loop incurs zero heap allocations.
    ///
    /// Returns `None` when the segment neither intersects the polygon boundary nor lies inside it,
    /// and `Some(dist_m)` when the segment touches or enters the polygon (`Some(0.0)` for a pure
    /// boundary touch from the outside).
    pub(crate) fn eval_closed_soft_with_scratch(
        &self,
        lon1: i32,
        lat1: i32,
        lon2: i32,
        lat2: i32,
        total_dist: f64,
        splits: &mut Vec<(i128, i128)>,
    ) -> Option<f64> {
        if self.points.len() < 2 {
            return None;
        }
        let p1 = RawCoord::new(lon1, lat1);
        let p2 = RawCoord::new(lon2, lat2);
        if p1 == p2 {
            return if self.is_within(i64::from(lon1), i64::from(lat1)) {
                Some(0.0)
            } else {
                None
            };
        }

        let (s_min_x, s_max_x) = if lon1 <= lon2 { (lon1, lon2) } else { (lon2, lon1) };
        let (s_min_y, s_max_y) = if lat1 <= lat2 { (lat1, lat2) } else { (lat2, lat1) };

        let ux = i128::from(lon2) - i128::from(lon1);
        let uy = i128::from(lat2) - i128::from(lat1);

        splits.clear();
        splits.push((0, 1));
        splits.push((1, 1));

        let push_interior = |splits: &mut Vec<(i128, i128)>, num: i128, den: i128| {
            if num > 0 && num < den {
                let g = gcd_i128(num, den);
                splits.push((num / g, den / g));
            }
        };

        let push_clamped_endpoint = |splits: &mut Vec<(i128, i128)>, pt: RawCoord| {
            let (num, den) = if ux != 0 {
                (i128::from(pt.ilon) - i128::from(lon1), ux)
            } else {
                (i128::from(pt.ilat) - i128::from(lat1), uy)
            };
            let (num, den) = if den > 0 { (num, den) } else { (-num, -den) };
            push_interior(splits, num, den);
        };

        let last = self.points.len() - 1;
        let mut prev_ep = self.points[last];
        let mut min_x = i64::from(prev_ep.ilon);
        let mut max_x = min_x;
        let mut min_y = i64::from(prev_ep.ilat);
        let mut max_y = min_y;
        let mut had_hit = false;

        for &ep2 in &self.points {
            let ep1 = prev_ep;
            prev_ep = ep2;

            let x2 = i64::from(ep2.ilon);
            let y2 = i64::from(ep2.ilat);
            min_x = min_x.min(x2);
            max_x = max_x.max(x2);
            min_y = min_y.min(y2);
            max_y = max_y.max(y2);

            let (e_min_x, e_max_x) = if ep1.ilon <= ep2.ilon {
                (ep1.ilon, ep2.ilon)
            } else {
                (ep2.ilon, ep1.ilon)
            };
            let (e_min_y, e_max_y) = if ep1.ilat <= ep2.ilat {
                (ep1.ilat, ep2.ilat)
            } else {
                (ep2.ilat, ep1.ilat)
            };
            if e_max_x < s_min_x || e_min_x > s_max_x || e_max_y < s_min_y || e_min_y > s_max_y {
                continue;
            }

            match intersect_2d_segments(p1, p2, ep1, ep2) {
                SegmentIntersection::Point { t_num, t_den } => {
                    had_hit = true;
                    push_interior(splits, t_num, t_den);
                }
                SegmentIntersection::Collinear => {
                    had_hit = true;
                    push_clamped_endpoint(splits, ep1);
                    push_clamped_endpoint(splits, ep2);
                }
                SegmentIntersection::Disjoint => {}
            }
        }

        if !had_hit {
            return if self.is_within(i64::from(lon1), i64::from(lat1)) {
                Some(total_dist)
            } else {
                None
            };
        }

        let poly_span = (max_x - min_x).max(max_y - min_y);
        let ox = i64::from(lon1);
        let oy = i64::from(lat1);
        let max_r = (max_x - ox)
            .abs()
            .max((ox - min_x).abs())
            .max((max_y - oy).abs())
            .max((oy - min_y).abs());

        if splits.len() == 2 {
            // Boundary touched only at t = 0 and/or t = 1; single interior midpoint suffices.
            return if self.is_within_at_param_bounded(p1, ux, uy, 1, 2, poly_span, max_r) {
                Some(total_dist)
            } else {
                Some(0.0)
            };
        }

        splits.sort_by(|a, b| {
            let lhs = a.0.checked_mul(b.1);
            let rhs = b.0.checked_mul(a.1);
            match (lhs, rhs) {
                (Some(l), Some(r)) => l.cmp(&r),
                _ => (a.0 as f64 / a.1 as f64).total_cmp(&(b.0 as f64 / b.1 as f64)),
            }
        });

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
            // Every point strictly inside `(na/da, nb/db)` has the exact same winding number
            // because no polygon edge crosses the open interval. Prefer a small power-of-two
            // denominator (verified exactly), falling back to the exact mediant `(na+nb)/(da+db)`
            // so real-world intervals stay on the `i64` fast path with zero midpoint GCD calls.
            const MAX_EXACT_DEN: i128 = 1_000_000_000_000_000_000;
            const FAST_DEN: i128 = 1024;
            let t_mid_f = 0.5 * (na as f64 / da as f64 + nb as f64 / db as f64);
            let m_fast = (t_mid_f * FAST_DEN as f64).round() as i128;
            let fast_ok = m_fast > 0
                && m_fast < FAST_DEN
                && na
                    .checked_mul(FAST_DEN)
                    .zip(m_fast.checked_mul(da))
                    .is_some_and(|(l, r)| l < r)
                && m_fast
                    .checked_mul(db)
                    .zip(nb.checked_mul(FAST_DEN))
                    .is_some_and(|(l, r)| l < r);
            let (m_num, m_den) = if fast_ok {
                (m_fast, FAST_DEN)
            } else {
                // Preserve the original exact-midpoint fallback (including its quantized
                // `2^40` path for denominators above `MAX_EXACT_DEN`) for parity on
                // adversarial razor-thin intervals.
                match (
                    na.checked_mul(db)
                        .and_then(|x| nb.checked_mul(da).and_then(|y| x.checked_add(y))),
                    da.checked_mul(db).and_then(|d| d.checked_mul(2)),
                ) {
                    (Some(num), Some(den)) if den > 0 => {
                        let g = gcd_i128(num, den);
                        let (rn, rd) = (num / g, den / g);
                        if rd <= MAX_EXACT_DEN {
                            (rn, rd)
                        } else {
                            let scale: i128 = 1 << 40;
                            (
                                ((t_mid_f * scale as f64).round() as i128).clamp(0, scale),
                                scale,
                            )
                        }
                    }
                    _ => {
                        let scale: i128 = 1 << 40;
                        (
                            ((t_mid_f * scale as f64).round() as i128).clamp(0, scale),
                            scale,
                        )
                    }
                }
            };
            if self.is_within_at_param_bounded(p1, ux, uy, m_num, m_den, poly_span, max_r) {
                inside_frac += nb as f64 / db as f64 - na as f64 / da as f64;
            }
        }
        Some(inside_frac * total_dist)
    }

    pub fn distance_within_polygon(&self, lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> f64 {
        let mut splits = Vec::new();
        self.distance_within_polygon_with_scratch(lon1, lat1, lon2, lat2, &mut splits)
    }

    pub fn distance_within_polygon_with_scratch(
        &self,
        lon1: i32,
        lat1: i32,
        lon2: i32,
        lat2: i32,
        splits: &mut Vec<(i128, i128)>,
    ) -> f64 {
        if self.points.len() < 2 {
            return 0.0;
        }
        let p1 = RawCoord::new(lon1, lat1);
        let p2 = RawCoord::new(lon2, lat2);
        if p1 == p2 {
            return 0.0;
        }

        if !self.closed {
            let (s_min_x, s_max_x) = if lon1 <= lon2 { (lon1, lon2) } else { (lon2, lon1) };
            let (s_min_y, s_max_y) = if lat1 <= lat2 { (lat1, lat2) } else { (lat2, lat1) };
            let mut prev_ep = self.points[0];
            let mut dist = 0.0;
            for &ep2 in &self.points[1..] {
                let ep1 = prev_ep;
                prev_ep = ep2;
                let (e_min_x, e_max_x) = if ep1.ilon <= ep2.ilon {
                    (ep1.ilon, ep2.ilon)
                } else {
                    (ep2.ilon, ep1.ilon)
                };
                let (e_min_y, e_max_y) = if ep1.ilat <= ep2.ilat {
                    (ep1.ilat, ep2.ilat)
                } else {
                    (ep2.ilat, ep1.ilat)
                };
                if e_max_x < s_min_x
                    || e_min_x > s_max_x
                    || e_max_y < s_min_y
                    || e_min_y > s_max_y
                {
                    continue;
                }
                if matches!(
                    intersect_2d_segments(p1, p2, ep1, ep2),
                    SegmentIntersection::Collinear
                ) {
                    let d1 = distance(p1.ilon, p1.ilat, p2.ilon, p2.ilat);
                    let d2 = distance(ep1.ilon, ep1.ilat, ep2.ilon, ep2.ilat);
                    let d3 = distance(p1.ilon, p1.ilat, ep2.ilon, ep2.ilat);
                    let d4 = distance(ep1.ilon, ep1.ilat, p2.ilon, p2.ilat);
                    dist += d1.min(d2).min(d3).min(d4);
                }
            }
            return dist;
        }

        let total_dist = distance(lon1, lat1, lon2, lat2);
        self.eval_closed_soft_with_scratch(lon1, lat1, lon2, lat2, total_dist, splits)
            .unwrap_or(0.0)
    }
}

#[inline]
fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    if a == 0 {
        return b.max(1);
    }
    if b == 0 {
        return a;
    }
    let shift = (a | b).trailing_zeros();
    a >>= a.trailing_zeros();
    loop {
        b >>= b.trailing_zeros();
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        b -= a;
        if b == 0 {
            return a << shift;
        }
    }
}

#[cold]
fn gcd_u128_binary(mut a: u128, mut b: u128) -> u128 {
    if a == 0 {
        return b.max(1);
    }
    if b == 0 {
        return a;
    }
    let shift = (a | b).trailing_zeros();
    a >>= a.trailing_zeros();
    loop {
        b >>= b.trailing_zeros();
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        b -= a;
        if b == 0 {
            return a << shift;
        }
    }
}

#[inline]
fn gcd_i128(a: i128, b: i128) -> i128 {
    let ua = a.unsigned_abs();
    let ub = b.unsigned_abs();
    if (ua | ub) <= u128::from(u64::MAX) {
        i128::from(gcd_u64(ua as u64, ub as u64))
    } else {
        gcd_u128_binary(ua, ub) as i128
    }
}

#[cold]
fn is_on_line_i128(px: i128, py: i128, p0x: i128, p0y: i128, p1x: i128, p1y: i128) -> bool {
    let v10x = px - p0x;
    let v10y = py - p0y;
    let v12x = p1x - p0x;
    let v12y = p1y - p0y;
    v10x * v12y == v10y * v12x
}

#[inline]
pub fn is_on_line(px: i64, py: i64, p0x: i64, p0y: i64, p1x: i64, p1y: i64) -> bool {
    let (min_x, max_x) = if p0x <= p1x { (p0x, p1x) } else { (p1x, p0x) };
    if px < min_x || px > max_x {
        return false;
    }
    let (min_y, max_y) = if p0y <= p1y { (p0y, p1y) } else { (p1y, p0y) };
    if py < min_y || py > max_y {
        return false;
    }
    if max_x.abs_diff(min_x) <= i32::MAX as u64 && max_y.abs_diff(min_y) <= i32::MAX as u64 {
        let v10x = px - p0x;
        let v10y = py - p0y;
        let v12x = p1x - p0x;
        let v12y = p1y - p0y;
        v10x * v12y == v10y * v12x
    } else {
        is_on_line_i128(
            i128::from(px),
            i128::from(py),
            i128::from(p0x),
            i128::from(p0y),
            i128::from(p1x),
            i128::from(p1y),
        )
    }
}

#[inline]
fn in_segment(p: RawCoord, s0: RawCoord, s1: RawCoord) -> bool {
    if s0.ilon != s1.ilon {
        (s0.ilon <= p.ilon && p.ilon <= s1.ilon) || (s0.ilon >= p.ilon && p.ilon >= s1.ilon)
    } else {
        (s0.ilat <= p.ilat && p.ilat <= s1.ilat) || (s0.ilat >= p.ilat && p.ilat >= s1.ilat)
    }
}

enum SegmentIntersection {
    Disjoint,
    Point { t_num: i128, t_den: i128 },
    Collinear,
}

#[inline]
fn intersect_2d_segments(
    s1p0: RawCoord,
    s1p1: RawCoord,
    s2p0: RawCoord,
    s2p1: RawCoord,
) -> SegmentIntersection {
    let ux = i64::from(s1p1.ilon) - i64::from(s1p0.ilon);
    let uy = i64::from(s1p1.ilat) - i64::from(s1p0.ilat);
    let vx = i64::from(s2p1.ilon) - i64::from(s2p0.ilon);
    let vy = i64::from(s2p1.ilat) - i64::from(s2p0.ilat);
    let wx = i64::from(s1p0.ilon) - i64::from(s2p0.ilon);
    let wy = i64::from(s1p0.ilat) - i64::from(s2p0.ilat);

    let max_or = ux.unsigned_abs()
        | uy.unsigned_abs()
        | vx.unsigned_abs()
        | vy.unsigned_abs()
        | wx.unsigned_abs()
        | wy.unsigned_abs();
    if max_or > i32::MAX as u64 {
        return intersect_2d_segments_i128(s1p0, s1p1, s2p0, s2p1);
    }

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
                SegmentIntersection::Point {
                    t_num: i128::from(t_num),
                    t_den: i128::from(t_den),
                }
            } else {
                SegmentIntersection::Disjoint
            };
        }
        let (a0, a1, denom) = if vx != 0 {
            (wx, i64::from(s1p1.ilon) - i64::from(s2p0.ilon), vx)
        } else {
            (wy, i64::from(s1p1.ilat) - i64::from(s2p0.ilat), vy)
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
            let coord = if lo == 0 { s2p0 } else { s2p1 };
            let (num, d_s1) = if ux != 0 {
                (i64::from(coord.ilon) - i64::from(s1p0.ilon), ux)
            } else {
                (i64::from(coord.ilat) - i64::from(s1p0.ilat), uy)
            };
            let (t_num, t_den) = if d_s1 > 0 { (num, d_s1) } else { (-num, -d_s1) };
            SegmentIntersection::Point {
                t_num: i128::from(t_num),
                t_den: i128::from(t_den),
            }
        } else {
            SegmentIntersection::Collinear
        };
    }

    let s_num = vx * wy - vy * wx;
    let t_num = ux * wy - uy * wx;
    if d > 0 {
        if s_num < 0 || s_num > d || t_num < 0 || t_num > d {
            return SegmentIntersection::Disjoint;
        }
        SegmentIntersection::Point {
            t_num: i128::from(s_num),
            t_den: i128::from(d),
        }
    } else {
        if s_num > 0 || s_num < d || t_num > 0 || t_num < d {
            return SegmentIntersection::Disjoint;
        }
        SegmentIntersection::Point {
            t_num: i128::from(-s_num),
            t_den: i128::from(-d),
        }
    }
}

#[cold]
fn intersect_2d_segments_i128(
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
        let inside = c.distance_within_circle(
            187_990_000,
            140_000_000,
            188_010_000,
            140_000_000,
            d_full,
        );
        assert!((inside - 200.0).abs() < 2.0, "inside={inside}");
    }

    #[test]
    fn concave_polygon_distance_within_polygon_sorts_intersections() {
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
        assert!(is_on_line(
            500_000_001,
            500_000_001,
            0,
            0,
            1_000_000_002,
            1_000_000_002
        ));
        assert!(!is_on_line(
            500_000_001,
            500_000_002,
            0,
            0,
            1_000_000_002,
            1_000_000_002
        ));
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

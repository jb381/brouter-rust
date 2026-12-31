//! Fast geodesic approximations matching `CheapRuler` and `CheapAngleMeter`.

use std::sync::LazyLock;

const ILATLNG_TO_LATLNG: f64 = 1e-6;
const KILOMETERS_TO_METERS: f64 = 1000.0;
const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

const SCALE_CACHE_LENGTH: usize = 1800;
const SCALE_CACHE_INCREMENT: i32 = 100_000;

static SCALE_CACHE: LazyLock<[[f64; 2]; SCALE_CACHE_LENGTH]> = LazyLock::new(|| {
    let mut cache = [[0.0f64; 2]; SCALE_CACHE_LENGTH];
    for (i, slot) in cache.iter_mut().enumerate() {
        *slot = calc_kx_ky_from_ilat(i as i32 * SCALE_CACHE_INCREMENT + SCALE_CACHE_INCREMENT / 2);
    }
    cache
});

fn calc_kx_ky_from_ilat(ilat: i32) -> [f64; 2] {
    let lat = DEG_TO_RAD * (f64::from(ilat) * ILATLNG_TO_LATLNG - 90.0);
    let cos = lat.cos();
    let cos2 = 2.0 * cos * cos - 1.0;
    let cos3 = 2.0 * cos * cos2 - cos;
    let cos4 = 2.0 * cos * cos3 - cos2;
    let cos5 = 2.0 * cos * cos4 - cos3;

    let kx =
        (111.41513 * cos - 0.09455 * cos3 + 0.00012 * cos5) * ILATLNG_TO_LATLNG * KILOMETERS_TO_METERS;
    let ky = (111.13209 - 0.56605 * cos2 + 0.0012 * cos4) * ILATLNG_TO_LATLNG * KILOMETERS_TO_METERS;
    [kx, ky]
}

/// Returns `[lon_to_meters, lat_to_meters]` multipliers for a given integer `ilat`.
#[inline]
pub fn lon_lat_to_meter_scales(ilat: i32) -> [f64; 2] {
    let idx = (ilat.max(0) as u32 / SCALE_CACHE_INCREMENT as u32)
        .min((SCALE_CACHE_LENGTH - 1) as u32) as usize;
    SCALE_CACHE[idx]
}

/// `(a + b) >> 1` for coordinates whose sum may not fit an `i32`, as in a damaged map.
#[inline(always)]
pub fn midpoint(a: i32, b: i32) -> i32 {
    (a & b) + ((a ^ b) >> 1)
}

/// `a - b` for coordinates whose difference may not fit an `i32`, as in a damaged map.
#[inline(always)]
pub fn difference(a: i32, b: i32) -> f64 {
    f64::from(a) - f64::from(b)
}

/// Computes geodesic distance in meters between two integer coordinates.
#[inline]
pub fn distance(ilon1: i32, ilat1: i32, ilon2: i32, ilat2: i32) -> f64 {
    let [kx, ky] = lon_lat_to_meter_scales(midpoint(ilat1, ilat2));
    let dlon = difference(ilon1, ilon2) * kx;
    let dlat = difference(ilat1, ilat2) * ky;
    (dlat * dlat + dlon * dlon).sqrt()
}

/// Rounds a length to whole meters, but at least 1 m.
///
/// Same result as `d.round().max(1.0) as i32` without the library call that `f64::round`
/// compiles to on targets lacking a matching rounding instruction (baseline x86-64, wasm32).
#[inline]
pub fn whole_meters(d: f64) -> i32 {
    let floor = d as i32;
    let up = i32::from(d - f64::from(floor) >= 0.5);
    floor.saturating_add(up).max(1)
}

/// Computes the destination integer coordinate `(ilon, ilat)` given start point,
/// distance in meters, and compass bearing in degrees.
///
/// Wraps longitude cleanly across the antimeridian (`[0, 360_000_000)`) and clamps
/// latitude to `[0, 180_000_000]`.
#[inline]
pub fn destination(lon1: i32, lat1: i32, distance_m: f64, angle_deg: f64) -> (i32, i32) {
    let [lon2m, lat2m] = lon_lat_to_meter_scales(lat1);
    let rad = (90.0 - angle_deg) * DEG_TO_RAD;
    let st = rad.sin();
    let ct = rad.cos();
    let dlon = if lon2m > 1e-6 {
        ct * distance_m / lon2m
    } else {
        0.0
    };
    let dlat = if lat2m > 1e-6 {
        st * distance_m / lat2m
    } else {
        0.0
    };
    let lon_wrapped = (f64::from(lon1) + dlon).round().rem_euclid(360_000_000.0) as i32;
    let lat_clamped = (f64::from(lat1) + dlat)
        .round()
        .clamp(0.0, 179_999_999.0) as i32;
    (lon_wrapped, lat_clamped)
}

/// Result of `calc_angle`, returning both the turn angle in degrees and its cosine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AngleResult {
    pub angle_deg: f64,
    pub cos_angle: f64,
}

/// [`AngleResult::cos_angle`] of [`calc_angle`], for callers that do not need the degrees.
#[inline]
pub fn calc_cos_angle(lon0: i32, lat0: i32, lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> f64 {
    let [lon2m, lat2m] = lon_lat_to_meter_scales(lat1);
    let dx10 = difference(lon1, lon0) * lon2m;
    let dy10 = difference(lat1, lat0) * lat2m;
    let dx21 = difference(lon2, lon1) * lon2m;
    let dy21 = difference(lat2, lat1) * lat2m;

    let dd2 = (dx10 * dx10 + dy10 * dy10) * (dx21 * dx21 + dy21 * dy21);
    if dd2 == 0.0 {
        return 1.0;
    }
    (dy10 * dy21 + dx10 * dx21) / dd2.sqrt()
}

/// Calculates the turn angle in degrees (`-180..=180`) and cosine defined by three
/// integer coordinates `(lon0, lat0) -> (lon1, lat1) -> (lon2, lat2)`.
#[inline]
pub fn calc_angle(
    lon0: i32,
    lat0: i32,
    lon1: i32,
    lat1: i32,
    lon2: i32,
    lat2: i32,
) -> AngleResult {
    let [lon2m, lat2m] = lon_lat_to_meter_scales(lat1);
    let dx10 = difference(lon1, lon0) * lon2m;
    let dy10 = difference(lat1, lat0) * lat2m;
    let dx21 = difference(lon2, lon1) * lon2m;
    let dy21 = difference(lat2, lat1) * lat2m;

    let dd2 = (dx10 * dx10 + dy10 * dy10) * (dx21 * dx21 + dy21 * dy21);
    if dd2 == 0.0 {
        return AngleResult {
            angle_deg: 0.0,
            cos_angle: 1.0,
        };
    }
    let dd = dd2.sqrt();

    let mut sinp = (dy10 * dx21 - dx10 * dy21) / dd;
    let cosp = (dy10 * dy21 + dx10 * dx21) / dd;

    let mut offset = 0.0;
    let mut s2 = sinp * sinp;
    if s2 > 0.5 {
        if sinp > 0.0 {
            offset = 90.0;
            sinp = -cosp;
        } else {
            offset = -90.0;
            sinp = cosp;
        }
        s2 = cosp * cosp;
    } else if cosp < 0.0 {
        sinp = -sinp;
        offset = if sinp > 0.0 { -180.0 } else { 180.0 };
    }
    let angle_deg = offset + sinp * (57.4539 + s2 * (9.57565 + s2 * (4.30904 + s2 * 2.56491)));
    AngleResult {
        angle_deg,
        cos_angle: cosp,
    }
}

/// Bearing angle in degrees (`-180..=180`) from point 1 to point 2 (matching `CheapAngleMeter.getAngle`).
#[inline]
pub fn bearing_angle(lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> f64 {
    let xdiff = difference(lat2, lat1);
    let ydiff = difference(lon2, lon1);
    ydiff.atan2(xdiff).to_degrees()
}

/// Compass direction in `[0, 360)`.
#[inline]
pub fn direction(lon1: i32, lat1: i32, lon2: i32, lat2: i32) -> f64 {
    normalize_angle(bearing_angle(lon1, lat1, lon2, lat2))
}

#[inline]
pub fn normalize_angle(a: f64) -> f64 {
    let r = a.rem_euclid(360.0);
    if r == 360.0 { 0.0 } else { r }
}

#[inline]
pub fn direction_diff(b1: f64, b2: f64) -> f64 {
    let mut r = (b2 - b1) % 360.0;
    if r < -180.0 {
        r += 360.0;
    }
    if r >= 180.0 {
        r -= 360.0;
    }
    r.abs()
}

/// Precomputed local metric projection geometry for a directed segment `(p1 -> p2)`.
#[derive(Debug, Clone, Copy)]
pub struct SegmentGeo {
    pub p1: crate::coord::RawCoord,
    pub p2: crate::coord::RawCoord,
    pub dx: f64,
    pub dy: f64,
    pub d2: f64,
    pub dlon2m: f64,
    pub dlat2m: f64,
}

/// Result of projecting a target coordinate onto a [`SegmentGeo`].
#[derive(Debug, Clone, Copy)]
pub struct SegmentProjection {
    pub radius: f64,
    /// Fraction measured from `p2` toward `p1` (matching Java's `wayFraction`).
    pub way_fraction: f64,
    pub point: crate::coord::RawCoord,
}

const FAST_REJECT_EPS: f64 = 1.0 + 1e-12;

#[inline(always)]
fn reject_perp_fast(num: f64, max_radius: f64, d: f64) -> bool {
    let threshold = max_radius * d;
    max_radius >= f64::MIN_POSITIVE
        && (f64::MIN_POSITIVE..f64::INFINITY).contains(&threshold)
        && num > threshold * FAST_REJECT_EPS
}

#[inline(always)]
fn reject_radius2_fast(r2: f64, max_radius: f64, inclusive: bool) -> bool {
    if max_radius >= f64::MIN_POSITIVE {
        let sq = max_radius * max_radius;
        return (f64::MIN_POSITIVE..f64::INFINITY).contains(&sq) && r2 > sq * FAST_REJECT_EPS;
    }
    if max_radius < 0.0 {
        return r2 >= 0.0;
    }
    if max_radius == 0.0 {
        return if inclusive { r2 > 0.0 } else { r2 >= 0.0 };
    }
    false
}

impl SegmentGeo {
    #[inline]
    pub fn new(
        p1: crate::coord::RawCoord,
        p2: crate::coord::RawCoord,
        dlon2m: f64,
        dlat2m: f64,
    ) -> Self {
        let dx = difference(p2.ilon, p1.ilon) * dlon2m;
        let dy = difference(p2.ilat, p1.ilat) * dlat2m;
        Self {
            p1,
            p2,
            dx,
            dy,
            d2: dy * dy + dx * dx,
            dlon2m,
            dlat2m,
        }
    }

    /// Segment length in meters (`sqrt(d2)`).
    #[inline]
    pub fn d(&self) -> f64 {
        self.d2.sqrt()
    }

    /// Projects `target` onto this segment if within `max_radius` meters.
    ///
    /// When `inclusive_perp` is `true`, uses `<=` on the initial perpendicular distance check
    /// (waypoint matching); otherwise uses strict `<` (nogo/endpoint check).
    #[inline]
    pub fn project_point(
        &self,
        target: crate::coord::RawCoord,
        max_radius: f64,
        inclusive_perp: bool,
    ) -> Option<SegmentProjection> {
        const SQ_REJECT_GUARD: f64 = 1.0 + 16.0 * f64::EPSILON;

        let x1 = difference(self.p1.ilon, target.ilon) * self.dlon2m;
        let y1 = difference(self.p1.ilat, target.ilat) * self.dlat2m;
        let x2 = difference(self.p2.ilon, target.ilon) * self.dlon2m;
        let y2 = difference(self.p2.ilat, target.ilat) * self.dlat2m;
        let r12 = x1 * x1 + y1 * y1;
        let r22 = x2 * x2 + y2 * y2;
        let max_r2 = max_radius * max_radius;
        let finite_max = max_radius.is_finite();

        if self.d2 == 0.0 {
            if reject_radius2_fast(r12, max_radius, inclusive_perp) {
                return None;
            }
            let radius = r12.sqrt();
            if if inclusive_perp {
                radius > max_radius
            } else {
                radius >= max_radius
            } {
                return None;
            }
            return Some(SegmentProjection {
                radius,
                way_fraction: 0.0,
                point: self.p1,
            });
        }
        let cross = if r12 < r22 {
            (y1 * self.dx - x1 * self.dy).abs()
        } else {
            (y2 * self.dx - x2 * self.dy).abs()
        };

        // Fast squared-distance perpendicular reject (skips sqrt + division).
        // Uses a 16-ULP guard band so boundary values fall through to exact legacy math.
        if finite_max && max_radius >= 0.0 {
            let lim2 = max_r2 * self.d2 * SQ_REJECT_GUARD;
            if lim2.is_finite() && cross * cross > lim2 {
                return None;
            }
        }

        let mut s1 = x1 * self.dx + y1 * self.dy;
        let mut s2 = x2 * self.dx + y2 * self.dy;
        if s1 < 0.0 {
            s1 = -s1;
            s2 = -s2;
        }

        // Fast squared-distance endpoint reject before paying for sqrt(d2) or sqrt(r2).
        if s2 > 0.0 && finite_max && max_radius >= 0.0 {
            let end_r2 = if s1 < s2 { r12 } else { r22 };
            let lim = max_r2 * SQ_REJECT_GUARD;
            if lim.is_finite() && end_r2 > lim {
                return None;
            }
        }

        // Exact legacy perpendicular & endpoint distance checks for bit-identical parity.
        let d = self.d2.sqrt();
        if reject_perp_fast(cross, max_radius, d) {
            return None;
        }
        let mut radius = cross / d;
        if if inclusive_perp {
            radius > max_radius
        } else {
            radius >= max_radius
        } {
            return None;
        }
        if s2 > 0.0 {
            let r2 = if s1 < s2 { r12 } else { r22 };
            if reject_radius2_fast(r2, max_radius, true) {
                return None;
            }
            radius = r2.sqrt();
            if radius > max_radius {
                return None;
            }
        }
        let (way_fraction, point) = if s2 < 0.0 {
            let wf = -s2 / (d * d);
            let xm = x2 - wf * self.dx;
            let ym = y2 - wf * self.dy;
            (
                wf,
                crate::coord::RawCoord::new(
                    (xm / self.dlon2m + f64::from(target.ilon)) as i32,
                    (ym / self.dlat2m + f64::from(target.ilat)) as i32,
                ),
            )
        } else if s1 > s2 {
            (0.0, self.p2)
        } else {
            (1.0, self.p1)
        };
        Some(SegmentProjection {
            radius,
            way_fraction,
            point,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_of_damaged_maps_do_not_overflow() {
        let extremes = [i32::MIN, i32::MIN + 1, -7, -1, 0, 1, 8, 140_000_001, i32::MAX];
        for a in extremes {
            for b in extremes {
                let (wide_a, wide_b) = (i64::from(a), i64::from(b));
                assert_eq!(i64::from(midpoint(a, b)), (wide_a + wide_b) >> 1);
                assert_eq!(difference(a, b), (wide_a - wide_b) as f64);
                assert!(distance(a, b, b, a).is_finite());
            }
        }
    }
    use crate::coord::RawCoord;

    #[test]
    fn cheap_ruler_distance() {
        let a = RawCoord::from_lon_lat(8.720897, 50.002515);
        let b = RawCoord::from_lon_lat(8.723658, 49.997510);
        let d = distance(a.ilon, a.ilat, b.ilon, b.ilat);
        // Straight-line distance is ~590 m
        assert!((d - 590.0).abs() < 5.0, "d={d}");
    }

    #[test]
    fn cheap_angle_cardinal_turns() {
        let c = RawCoord::from_lon_lat(8.7, 50.0);
        let s = RawCoord::new(c.ilon, c.ilat - 10_000);
        let n = RawCoord::new(c.ilon, c.ilat + 10_000);
        let e = RawCoord::new(c.ilon + 10_000, c.ilat);
        let w = RawCoord::new(c.ilon - 10_000, c.ilat);

        // Straight north
        let straight = calc_angle(s.ilon, s.ilat, c.ilon, c.ilat, n.ilon, n.ilat);
        assert!(straight.angle_deg.abs() < 0.01);
        assert!((straight.cos_angle - 1.0).abs() < 1e-6);

        // Right turn (north -> east) => +90 deg
        let right = calc_angle(s.ilon, s.ilat, c.ilon, c.ilat, e.ilon, e.ilat);
        assert!((right.angle_deg - 90.0).abs() < 0.2, "right={}", right.angle_deg);

        // Left turn (north -> west) => -90 deg
        let left = calc_angle(s.ilon, s.ilat, c.ilon, c.ilat, w.ilon, w.ilat);
        assert!((left.angle_deg + 90.0).abs() < 0.2, "left={}", left.angle_deg);
    }

    #[test]
    fn direction_normalization() {
        assert!((direction_diff(10.0, 350.0) - 20.0).abs() < 1e-9);
        assert!((direction_diff(350.0, 10.0) - 20.0).abs() < 1e-9);
    }

    #[test]
    fn destination_wraps_antimeridian_and_clamps_poles() {
        // Just west of +180° heading East (90°) wraps to just east of -180° (near 0)
        let (lon_e, lat_e) = destination(359_990_000, 90_000_000, 5_000.0, 90.0);
        assert!(
            (0..100_000).contains(&lon_e),
            "expected wrapped east lon, got {lon_e}"
        );
        assert!((89_990_000..=90_010_000).contains(&lat_e));

        // Just east of -180° heading West (270°) wraps near 360_000_000
        let (lon_w, _) = destination(10_000, 90_000_000, 5_000.0, 270.0);
        assert!(
            (359_900_000..360_000_000).contains(&lon_w),
            "expected wrapped west lon, got {lon_w}"
        );

        // Near North Pole heading North clamps cleanly inside valid [0, 179_999_999]
        let (_, lat_n) = destination(180_000_000, 179_995_000, 5_000.0, 0.0);
        assert_eq!(lat_n, 179_999_999);
    }

    #[test]
    fn project_point_zero_length_segment() {
        let p = RawCoord::from_lon_lat(8.7, 50.0);
        let [kx, ky] = lon_lat_to_meter_scales(p.ilat);
        let seg = SegmentGeo::new(p, p, kx, ky);
        assert_eq!(seg.d(), 0.0);

        // Exact hit: inclusive vs exclusive at max_radius == 0.0
        let hit_inc = seg.project_point(p, 0.0, true).expect("inclusive exact hit");
        assert_eq!(hit_inc.radius, 0.0);
        assert_eq!(hit_inc.way_fraction, 0.0);
        assert_eq!(hit_inc.point, p);
        assert!(seg.project_point(p, 0.0, false).is_none());

        // Nearby point within radius returns finite distance, never NaN
        let near = RawCoord::new(p.ilon + 100, p.ilat);
        let proj = seg.project_point(near, 50.0, false).expect("within radius");
        assert!(proj.radius.is_finite() && proj.radius > 0.0 && proj.radius < 50.0);
        assert_eq!(proj.way_fraction, 0.0);
        assert_eq!(proj.point, p);

        // Point outside radius returns None
        assert!(seg.project_point(near, proj.radius, false).is_none());
        assert!(seg.project_point(near, proj.radius, true).is_some());
    }

    #[test]
    fn whole_meters_matches_library_rounding() {
        let reference = |d: f64| d.round().max(1.0) as i32;
        let below_half = 0.499_999_999_999_999_94;
        for d in [
            0.0, -0.0, -3.7, below_half, 0.5, 1.0, 1.5, 2.5, 1e9, 2_147_483_646.5, 2_147_483_647.5,
            1e300, f64::INFINITY, f64::NEG_INFINITY, f64::NAN,
        ] {
            assert_eq!(whole_meters(d), reference(d), "{d}");
        }
        let mut state = 1u64;
        for _ in 0..200_000 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let d = (state >> 20) as f64 / 65_536.0;
            for d in [d, d * 1e-3, d * 1e-6, (d * 1e-6).floor() + 0.5] {
                assert_eq!(whole_meters(d), reference(d), "{d}");
            }
        }
    }

    #[test]
    fn calc_cos_angle_is_bit_identical_to_calc_angle() {
        let mut state = 7u64;
        let mut next = |range: i32| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 33) as i32 % range
        };
        for _ in 0..200_000 {
            let (lon1, lat1) = (188_000_000 + next(9_999), 60_000_000 + next(90_000_000));
            // Small ranges make repeated points and straight lines common.
            let range = [3, 50, 5_000][next(3) as usize];
            let (lon0, lat0) = (lon1 - range / 2 + next(range), lat1 - range / 2 + next(range));
            let (lon2, lat2) = (lon1 - range / 2 + next(range), lat1 - range / 2 + next(range));
            assert_eq!(
                calc_cos_angle(lon0, lat0, lon1, lat1, lon2, lat2).to_bits(),
                calc_angle(lon0, lat0, lon1, lat1, lon2, lat2).cos_angle.to_bits()
            );
        }
    }

    #[test]
    fn lon_lat_to_meter_scales_edge_clamping() {
        for &ilat in &[i32::MIN, -1_000_000, -100_000, -1, 0, 99_999] {
            assert_eq!(lon_lat_to_meter_scales(ilat), SCALE_CACHE[0], "ilat={ilat}");
        }
        assert_eq!(lon_lat_to_meter_scales(100_000), SCALE_CACHE[1]);
        assert_eq!(lon_lat_to_meter_scales(179_899_999), SCALE_CACHE[1798]);
        for &ilat in &[179_900_000, 180_000_000, i32::MAX] {
            assert_eq!(
                lon_lat_to_meter_scales(ilat),
                SCALE_CACHE[SCALE_CACHE_LENGTH - 1],
                "ilat={ilat}"
            );
        }
    }

    #[test]
    fn project_point_special_radii() {
        let p1 = RawCoord::from_lon_lat(8.7, 50.0);
        let p2 = RawCoord::new(p1.ilon + 10_000, p1.ilat);
        let [kx, ky] = lon_lat_to_meter_scales(p1.ilat);
        let seg = SegmentGeo::new(p1, p2, kx, ky);
        let off = RawCoord::new(p1.ilon + 5_000, p1.ilat + 500);

        assert!(seg.project_point(off, -10.0, true).is_none());
        assert!(seg.project_point(off, -10.0, false).is_none());
        assert!(seg.project_point(off, 0.0, true).is_none());
        assert!(seg.project_point(off, 1e200, false).is_some());
        assert!(seg.project_point(off, f64::INFINITY, false).is_some());
        // Exact on-segment hit at radius 0
        let on_seg = RawCoord::new(p1.ilon + 5_000, p1.ilat);
        assert!(seg.project_point(on_seg, 0.0, true).is_some());
        assert!(seg.project_point(on_seg, 0.0, false).is_none());
    }
}

//! Randomized differential tests proving exact geometric parity between the
//! reference `i128` linear-scan implementation and the optimized `i64` + AABB +
//! spatial-grid + zero-alloc implementation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use brouter_core::config::{RoutingConfig, SearchContext, SegmentEval, SegmentTarget};
use brouter_core::nogo::is_on_line;
use brouter_core::{NogoArea, NogoPolygon, RoutingRequest};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_util::{RawCoord, distance};

// ============================================================================
// Verbatim baseline oracle (exact copy of pre-optimization nogo.rs & config.rs)
// ============================================================================
#[allow(dead_code)]
mod oracle {
    use brouter_core::config::{SegmentEval, SegmentTarget};
    use brouter_util::{RawCoord, SegmentGeo, distance, lon_lat_to_meter_scales};

    #[derive(Debug, Clone)]
    pub struct OracleNogoArea {
        pub name: String,
        pub center: RawCoord,
        pub radius: f64,
        pub weight: Option<f64>,
        pub polygon: Option<OracleNogoPolygon>,
    }

    impl OracleNogoArea {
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
            let poly = OracleNogoPolygon { points, closed };
            let (center, radius) = poly.calc_bounding_circle();
            Self {
                name: name.into(),
                center,
                radius,
                weight,
                polygon: Some(poly),
            }
        }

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

    #[derive(Debug, Clone)]
    pub struct OracleNogoPolygon {
        pub points: Vec<RawCoord>,
        pub closed: bool,
    }

    impl OracleNogoPolygon {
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
                if !matches!(
                    intersect_2d_segments(p0, p1, p2, p3),
                    SegmentIntersection::Disjoint
                ) {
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
            self.is_within_at_param(RawCoord::new(px as i32, py as i32), 0, 0, 0, 1)
        }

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
                const MAX_EXACT_DEN: i128 = 1_000_000_000_000_000_000;
                let (m_num, m_den) = match (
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

    pub fn is_on_line(px: i64, py: i64, p0x: i64, p0y: i64, p1x: i64, p1y: i64) -> bool {
        let px = i128::from(px);
        let py = i128::from(py);
        let p0x = i128::from(p0x);
        let p0y = i128::from(p0y);
        let p1x = i128::from(p1x);
        let p1y = i128::from(p1y);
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

    pub struct OracleSearchContext {
        pub all_nogos: Vec<OracleNogoArea>,
        pub active_nogos: Vec<OracleNogoArea>,
        pub active_target: Option<SegmentTarget>,
        pub pending_endpoint: Option<SegmentTarget>,
        pub is_endpoint: bool,
        pub start_matched: bool,
        pub start_match_radius: f64,
    }

    impl OracleSearchContext {
        pub fn new(nogos: Vec<OracleNogoArea>) -> Self {
            Self {
                active_nogos: nogos.clone(),
                all_nogos: nogos,
                active_target: None,
                pending_endpoint: None,
                is_endpoint: false,
                start_matched: false,
                start_match_radius: f64::INFINITY,
            }
        }

        pub fn clean_nogo_list(&mut self, waypoints: &[RawCoord]) {
            self.active_nogos = self
                .all_nogos
                .iter()
                .filter(|nogo| !waypoints.iter().any(|&wp| nogo.contains_point(wp)))
                .cloned()
                .collect();
        }

        pub fn restore_nogo_list(&mut self) {
            self.active_nogos = self.all_nogos.clone();
        }

        pub fn set_waypoint(
            &mut self,
            target: SegmentTarget,
            pending: Option<SegmentTarget>,
            is_endpoint: bool,
        ) {
            self.active_target = Some(target);
            self.pending_endpoint = pending;
            self.is_endpoint = is_endpoint;
            self.start_matched = false;
            self.start_match_radius = f64::INFINITY;
        }

        pub fn check_pending_endpoint(&mut self) -> bool {
            if let Some(ep) = self.pending_endpoint.take() {
                self.active_target = Some(ep);
                self.is_endpoint = true;
                true
            } else {
                false
            }
        }

        pub fn unset_waypoint(&mut self) {
            self.active_target = None;
            self.pending_endpoint = None;
            self.is_endpoint = false;
            self.start_matched = false;
            self.start_match_radius = f64::INFINITY;
        }

        pub fn calc_distance(
            &mut self,
            mut lon1: i32,
            mut lat1: i32,
            mut lon2: i32,
            mut lat2: i32,
            accumulated_nogo_cost: f64,
        ) -> SegmentEval {
            let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
            let mut seg = SegmentGeo::new(
                RawCoord::new(lon1, lat1),
                RawCoord::new(lon2, lat2),
                dlon2m,
                dlat2m,
            );

            let mut shortest_match = false;
            let mut way_fraction = 0.0;
            let mut shortest_coord = RawCoord::new(lon1, lat1);
            let mut nogo_cost = accumulated_nogo_cost;

            if let Some(target) = self.active_target.as_mut()
                && let Some(proj) = seg.project_point(target.coord, target.radius, false)
            {
                shortest_match = true;
                target.radius = proj.radius;
                way_fraction = proj.way_fraction;
                shortest_coord = proj.point;

                if self.is_endpoint {
                    way_fraction = 1.0 - way_fraction;
                    lon2 = shortest_coord.ilon;
                    lat2 = shortest_coord.ilat;
                } else {
                    self.start_matched = true;
                    self.start_match_radius = proj.radius;
                    nogo_cost = 0.0;
                    lon1 = shortest_coord.ilon;
                    lat1 = shortest_coord.ilat;
                }
                seg = SegmentGeo::new(
                    RawCoord::new(lon1, lat1),
                    RawCoord::new(lon2, lat2),
                    dlon2m,
                    dlat2m,
                );
            }

            if seg.d() > 0.0 {
                for nogo in &self.active_nogos {
                    if seg.project_point(nogo.center, nogo.radius, false).is_none() {
                        continue;
                    }

                    match &nogo.polygon {
                        None => match nogo.weight {
                            None => nogo_cost = -1.0,
                            Some(w) => {
                                if nogo_cost >= 0.0 {
                                    nogo_cost +=
                                        nogo.distance_within_circle(lon1, lat1, lon2, lat2, seg.d())
                                            * w;
                                }
                            }
                        },
                        Some(poly) => {
                            let hit = poly.intersects(lon1, lat1, lon2, lat2)
                                || (poly.closed
                                    && (poly.is_within(i64::from(lon1), i64::from(lat1))
                                        || poly.is_within(i64::from(lon2), i64::from(lat2))));
                            if hit {
                                match nogo.weight {
                                    None => nogo_cost = -1.0,
                                    Some(w) => {
                                        if nogo_cost >= 0.0 {
                                            nogo_cost += if poly.closed {
                                                poly.distance_within_polygon(
                                                    lon1, lat1, lon2, lat2,
                                                ) * w
                                            } else {
                                                w
                                            };
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            SegmentEval {
                dist_m: seg.d().round().max(1.0) as i32,
                nogo_cost,
                shortest_match,
                way_fraction,
                shortest_coord,
            }
        }
    }
}

use oracle::{OracleNogoArea, OracleNogoPolygon, OracleSearchContext};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (i64::from(hi) - i64::from(lo) + 1) as u64;
        (i64::from(lo) + (self.next_u64() % span) as i64) as i32
    }

    fn unit_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + self.unit_f64() * (hi - lo)
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn load_profile() -> Arc<CompiledProfile> {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
    let lookups = Arc::new(
        LookupMetadata::from_file(base.join("lookups.dat")).expect("load lookups.dat"),
    );
    Arc::new(
        CompiledProfile::from_file(
            base.join("trekking.brf"),
            lookups,
            &HashMap::new(),
        )
        .expect("load trekking.brf"),
    )
}

fn to_oracle(n: &NogoArea) -> OracleNogoArea {
    match &n.polygon {
        None => OracleNogoArea {
            name: n.name.clone(),
            center: n.center,
            radius: n.radius,
            weight: n.weight,
            polygon: None,
        },
        Some(p) => OracleNogoArea {
            name: n.name.clone(),
            center: n.center,
            radius: n.radius,
            weight: n.weight,
            polygon: Some(OracleNogoPolygon {
                points: p.points.clone(),
                closed: p.closed,
            }),
        },
    }
}

fn make_pair(
    profile: &Arc<CompiledProfile>,
    nogos: Vec<NogoArea>,
) -> (SearchContext, OracleSearchContext) {
    let oracle_nogos = nogos.iter().map(to_oracle).collect();
    let req = RoutingRequest::new(vec![]);
    let cfg = RoutingConfig::from_profile(profile, &req);
    (
        SearchContext::new(Arc::clone(profile), cfg, nogos, None),
        OracleSearchContext::new(oracle_nogos),
    )
}

fn assert_eval_eq(label: &str, case_idx: usize, got: SegmentEval, expected: SegmentEval) {
    assert_eq!(got.dist_m, expected.dist_m, "{label}[{case_idx}] dist_m mismatch");
    assert_eq!(
        got.shortest_match, expected.shortest_match,
        "{label}[{case_idx}] shortest_match mismatch"
    );
    assert_eq!(
        got.shortest_coord, expected.shortest_coord,
        "{label}[{case_idx}] shortest_coord mismatch"
    );
    assert_eq!(
        got.way_fraction.to_bits(),
        expected.way_fraction.to_bits(),
        "{label}[{case_idx}] way_fraction mismatch: got={} exp={}",
        got.way_fraction,
        expected.way_fraction
    );

    if expected.nogo_cost.is_nan() {
        assert!(
            got.nogo_cost.is_nan(),
            "{label}[{case_idx}] expected NaN nogo_cost, got {}",
            got.nogo_cost
        );
    } else {
        assert_eq!(
            got.nogo_cost.to_bits(),
            expected.nogo_cost.to_bits(),
            "{label}[{case_idx}] nogo_cost mismatch: got={} exp={}",
            got.nogo_cost,
            expected.nogo_cost
        );
    }
}

#[test]
fn replacing_nogos_rebuilds_index_and_active_set() {
    let center = RawCoord::new(188_500_000, 140_000_000);
    let area = NogoArea::circle("test".to_owned(), center, 100.0, None);
    let (mut ctx, _) = make_pair(&load_profile(), vec![area.clone()]);
    ctx.replace_nogos(vec![]);
    ctx.restore_nogo_list();
    assert!(ctx.all_nogos().is_empty());
    assert_eq!(ctx.active_nogo_count(), 0);
    ctx.replace_nogos(vec![area]);
    assert!(ctx.is_nogo_active(0));
    ctx.clean_nogo_list(&[center]);
    assert!(!ctx.is_nogo_active(0));
    assert_eq!(ctx.all_nogos().len(), 1);
}

#[test]
fn diff_circles_counts_radii_and_extreme_locations() {
    let profile = load_profile();
    let mut rng = Rng::new(0xD1FF_0001);

    let regions = [
        ("mid_lat", 188_500_000i32, 140_000_000i32, 40_000i32),
        ("north_pole", 180_000_000, 179_500_000, 400_000),
        ("south_pole", 180_000_000, 500_000, 400_000),
        ("anti_east", 359_990_000, 90_000_000, 8_000),
        ("anti_west", 10_000, 90_000_000, 8_000),
    ];

    for (reg_name, base_lon, base_lat, spread) in regions {
        for &count in &[1usize, 5, 8, 9, 50, 200] {
            let mut nogos = Vec::with_capacity(count);
            for i in 0..count {
                let cx = (base_lon + rng.range_i32(-spread, spread)).clamp(0, 359_999_999);
                let cy = (base_lat + rng.range_i32(-spread, spread)).clamp(0, 179_999_999);
                let r = match i % 10 {
                    0 => 1.0,
                    1 => 0.0,
                    2 => -10.0,
                    3 => 500_000.0,
                    4 if i == 4 && count >= 9 => f64::INFINITY,
                    5 if i == 5 && count >= 9 => f64::NAN,
                    _ => rng.range_f64(25.0, 600.0),
                };
                let w = match i % 5 {
                    0 => None,
                    1 => Some(0.0),
                    2 => Some(0.5),
                    3 => Some(10.0),
                    _ => Some(rng.range_f64(1.0, 50.0)),
                };
                nogos.push(NogoArea::circle(format!("c{i}"), RawCoord::new(cx, cy), r, w));
            }

            // Check direct contains_point & distance_within_circle on a subset
            for (k, n) in nogos.iter().take(10).enumerate() {
                let on = to_oracle(n);
                let pt = RawCoord::new(
                    (n.center.ilon + rng.range_i32(-500, 500)).clamp(0, 359_999_999),
                    (n.center.ilat + rng.range_i32(-500, 500)).clamp(0, 179_999_999),
                );
                assert_eq!(n.contains_point(pt), on.contains_point(pt), "{reg_name} c{k}");
                let p2 = RawCoord::new(
                    (pt.ilon + rng.range_i32(-1_000, 1_000)).clamp(0, 359_999_999),
                    (pt.ilat + rng.range_i32(-1_000, 1_000)).clamp(0, 179_999_999),
                );
                let d = distance(pt.ilon, pt.ilat, p2.ilon, p2.ilat);
                let got_d = n.distance_within_circle(pt.ilon, pt.ilat, p2.ilon, p2.ilat, d);
                let exp_d = on.distance_within_circle(pt.ilon, pt.ilat, p2.ilon, p2.ilat, d);
                if exp_d.is_nan() {
                    assert!(got_d.is_nan());
                } else {
                    assert_eq!(got_d.to_bits(), exp_d.to_bits());
                }
            }

            let (mut ctx, mut octx) = make_pair(&profile, nogos.clone());
            let seg_count = if count >= 50 { 250 } else { 150 };
            for s in 0..seg_count {
                let (x1, y1, x2, y2) = if s == 0 {
                    // Zero-length segment
                    (base_lon, base_lat, base_lon, base_lat)
                } else if s == 1 {
                    // Long north-south segment testing midpoint latitude scale shift!
                    let c = nogos[0].center;
                    (
                        (c.ilon + 1_497).clamp(0, 359_999_999),
                        c.ilat,
                        (c.ilon + 1_497).clamp(0, 359_999_999),
                        179_900_000,
                    )
                } else if s == 2 {
                    // Long south-going segment toward south pole
                    let c = nogos[0].center;
                    (
                        (c.ilon - 1_497).clamp(0, 359_999_999),
                        c.ilat,
                        (c.ilon - 1_497).clamp(0, 359_999_999),
                        100_000,
                    )
                } else {
                    let x1 = (base_lon + rng.range_i32(-spread, spread)).clamp(0, 359_999_999);
                    let y1 = (base_lat + rng.range_i32(-spread, spread)).clamp(0, 179_999_999);
                    let dx = rng.range_i32(-10_000, 10_000);
                    let dy = rng.range_i32(-10_000, 10_000);
                    let x2 = (x1 + dx).clamp(0, 359_999_999);
                    let y2 = (y1 + dy).clamp(0, 179_999_999);
                    (x1, y1, x2, y2)
                };

                let init_cost = match s % 4 {
                    0 => 0.0,
                    1 => 12.5,
                    2 => -1.0,
                    _ => 0.0,
                };
                let got = ctx.calc_distance(x1, y1, x2, y2, init_cost);
                let exp = octx.calc_distance(x1, y1, x2, y2, init_cost);
                assert_eval_eq(&format!("circles_{reg_name}_{count}"), s, got, exp);
            }
        }
    }

    // Explicit regression test for the exact mid-latitude -> high-latitude scale-shift counterexample
    let c = NogoArea::circle("scale_shift", RawCoord::new(188_500_000, 140_000_000), 100.0, None);
    let (mut ctx, mut octx) = make_pair(&profile, vec![c]);
    let got = ctx.calc_distance(188_501_497, 140_000_000, 188_501_497, 180_000_000, 0.0);
    let exp = octx.calc_distance(188_501_497, 140_000_000, 188_501_497, 180_000_000, 0.0);
    assert_eval_eq("scale_shift_counterexample", 0, got, exp);
    assert_eq!(got.nogo_cost, -1.0);
}

fn build_shape_catalog(rng: &mut Rng, bx: i32, by: i32) -> Vec<(String, Vec<RawCoord>)> {
    let mut shapes = Vec::new();
    // 1. Box
    shapes.push((
        "box".into(),
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 4_000, by),
            RawCoord::new(bx + 4_000, by + 4_000),
            RawCoord::new(bx, by + 4_000),
        ],
    ));
    // 2. U-shape concave
    shapes.push((
        "u_shape".into(),
        vec![
            RawCoord::new(bx + 7_000, by + 10_000),
            RawCoord::new(bx + 7_000, by + 3_000),
            RawCoord::new(bx + 3_000, by + 3_000),
            RawCoord::new(bx + 3_000, by + 10_000),
            RawCoord::new(bx, by + 10_000),
            RawCoord::new(bx, by),
            RawCoord::new(bx + 10_000, by),
            RawCoord::new(bx + 10_000, by + 10_000),
        ],
    ));
    // 3. Comb / sawtooth
    let mut comb = vec![RawCoord::new(bx, by)];
    for i in 0..8 {
        comb.push(RawCoord::new(bx + i * 1_000, by + 5_000));
        comb.push(RawCoord::new(bx + i * 1_000 + 500, by + 1_500));
    }
    comb.push(RawCoord::new(bx + 8_000, by));
    shapes.push(("comb".into(), comb));
    // 4. Self-intersecting bowtie
    shapes.push((
        "bowtie".into(),
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 6_000, by + 6_000),
            RawCoord::new(bx + 6_000, by),
            RawCoord::new(bx, by + 6_000),
        ],
    ));
    // 5. Collinear + horizontal edges + repeated vertices
    shapes.push((
        "collinear_repeated".into(),
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 2_000, by),
            RawCoord::new(bx + 2_000, by),
            RawCoord::new(bx + 6_000, by),
            RawCoord::new(bx + 6_000, by + 3_000),
            RawCoord::new(bx + 6_000, by + 6_000),
            RawCoord::new(bx, by + 6_000),
        ],
    ));
    // 6. Skinny triangle
    shapes.push((
        "skinny_tri".into(),
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 100_000, by + 1_000),
            RawCoord::new(bx, by - 1),
        ],
    ));
    // 7. 32-vertex star
    let mut star = Vec::with_capacity(32);
    for k in 0..32 {
        let ang = (k as f64) * std::f64::consts::TAU / 32.0;
        let rad = if k % 2 == 0 { 5_000.0 } else { 2_000.0 };
        star.push(RawCoord::new(
            bx + 5_000 + (rad * ang.cos()).round() as i32,
            by + 5_000 + (rad * ang.sin()).round() as i32,
        ));
    }
    shapes.push(("star32".into(), star));
    // 8. Degenerates: 0, 1, 2 points, all-collinear
    shapes.push(("empty".into(), vec![]));
    shapes.push(("one_pt".into(), vec![RawCoord::new(bx, by)]));
    shapes.push((
        "two_pt".into(),
        vec![RawCoord::new(bx, by), RawCoord::new(bx + 3_000, by + 1_000)],
    ));
    shapes.push((
        "all_collinear".into(),
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 1_000, by + 1_000),
            RawCoord::new(bx + 4_000, by + 4_000),
            RawCoord::new(bx + 2_000, by + 2_000),
        ],
    ));
    // 9. Random jittered polygon
    let mut rand_poly = Vec::with_capacity(16);
    for _ in 0..16 {
        rand_poly.push(RawCoord::new(
            bx + rng.range_i32(-4_000, 10_000),
            by + rng.range_i32(-4_000, 10_000),
        ));
    }
    shapes.push(("random_self_x".into(), rand_poly));
    shapes
}

#[test]
fn diff_closed_polygons_all_shapes_and_windings() {
    let profile = load_profile();
    let mut rng = Rng::new(0xD1FF_0002);

    let bases = [
        ("mid", 188_500_000i32, 140_000_000i32),
        ("north_pole", 180_000_000, 179_500_000),
        ("antimeridian", 359_850_000, 90_000_000),
    ];

    for (reg, bx, by) in bases {
        let catalog = build_shape_catalog(&mut rng, bx, by);
        for (shape_name, pts) in catalog {
            for reversed in [false, true] {
                let mut p = pts.clone();
                if reversed {
                    p.reverse();
                }
                let poly = NogoPolygon {
                    points: p.clone(),
                    closed: true,
                };
                let opoly = OracleNogoPolygon {
                    points: p.clone(),
                    closed: true,
                };

                // Test primitives on randomized + vertex/edge-aligned segments
                for s in 0..80 {
                    let (x1, y1, x2, y2) = if !p.is_empty() && s < 15 {
                        let a = p[s % p.len()];
                        let b = p[(s + 1) % p.len()];
                        match s % 5 {
                            0 => (a.ilon, a.ilat, b.ilon, b.ilat),
                            1 => (a.ilon - 500, a.ilat, a.ilon + 500, a.ilat),
                            2 => (a.ilon, a.ilat - 500, a.ilon, a.ilat + 500),
                            3 => (a.ilon, a.ilat, a.ilon, a.ilat),
                            _ => (b.ilon, b.ilat, a.ilon, a.ilat),
                        }
                    } else {
                        let x1 = bx + rng.range_i32(-3_000, 13_000);
                        let y1 = by + rng.range_i32(-3_000, 13_000);
                        let x2 = bx + rng.range_i32(-3_000, 13_000);
                        let y2 = by + rng.range_i32(-3_000, 13_000);
                        (x1, y1, x2, y2)
                    };

                    assert_eq!(
                        poly.is_within(i64::from(x1), i64::from(y1)),
                        opoly.is_within(i64::from(x1), i64::from(y1)),
                        "{reg}/{shape_name}/rev={reversed} is_within({x1},{y1})"
                    );
                    assert_eq!(
                        poly.intersects(x1, y1, x2, y2),
                        opoly.intersects(x1, y1, x2, y2),
                        "{reg}/{shape_name}/rev={reversed} intersects({x1},{y1},{x2},{y2})"
                    );
                    let d_got = poly.distance_within_polygon(x1, y1, x2, y2);
                    let d_exp = opoly.distance_within_polygon(x1, y1, x2, y2);
                    assert_eq!(
                        d_got.to_bits(),
                        d_exp.to_bits(),
                        "{reg}/{shape_name}/rev={reversed} dist({x1},{y1},{x2},{y2}): got={d_got} exp={d_exp}"
                    );
                }

                // Also test through SearchContext (hard, soft, weight=0.0)
                for weight in [None, Some(0.0), Some(3.25)] {
                    let area = NogoArea::polygon(shape_name.to_string(), p.clone(), true, weight);
                    let (mut ctx, mut octx) = make_pair(&profile, vec![area]);
                    for s in 0..25 {
                        let x1 = bx + rng.range_i32(-4_000, 14_000);
                        let y1 = by + rng.range_i32(-4_000, 14_000);
                        let x2 = bx + rng.range_i32(-4_000, 14_000);
                        let y2 = by + rng.range_i32(-4_000, 14_000);
                        let got = ctx.calc_distance(x1, y1, x2, y2, 0.0);
                        let exp = octx.calc_distance(x1, y1, x2, y2, 0.0);
                        assert_eval_eq(
                            &format!("poly_{reg}_{shape_name}_{reversed}_{weight:?}"),
                            s,
                            got,
                            exp,
                        );
                    }
                }
            }
        }
    }

    // Batches of 1, 5, 9, 50 polygons through SearchContext (exercises spatial grid)
    for &count in &[1usize, 5, 9, 50] {
        let mut nogos = Vec::with_capacity(count);
        for i in 0..count {
            let cx = 188_500_000 + rng.range_i32(-40_000, 40_000);
            let cy = 140_000_000 + rng.range_i32(-40_000, 40_000);
            let mut pts = Vec::with_capacity(16);
            for k in 0..16 {
                let ang = (k as f64) * std::f64::consts::TAU / 16.0;
                let rad = if k % 2 == 0 { 4_000.0 } else { 1_800.0 };
                pts.push(RawCoord::new(
                    cx + (rad * ang.cos()).round() as i32,
                    cy + (rad * ang.sin()).round() as i32,
                ));
            }
            let w = match i % 4 {
                0 => None,
                1 => Some(0.0),
                _ => Some(rng.range_f64(0.5, 8.0)),
            };
            nogos.push(NogoArea::polygon(format!("bp{i}"), pts, true, w));
        }
        let (mut ctx, mut octx) = make_pair(&profile, nogos);
        for s in 0..300 {
            let x1 = 188_500_000 + rng.range_i32(-50_000, 50_000);
            let y1 = 140_000_000 + rng.range_i32(-50_000, 50_000);
            let x2 = x1 + rng.range_i32(-8_000, 8_000);
            let y2 = y1 + rng.range_i32(-8_000, 8_000);
            let got = ctx.calc_distance(x1, y1, x2, y2, 0.0);
            let exp = octx.calc_distance(x1, y1, x2, y2, 0.0);
            assert_eval_eq(&format!("poly_batch_{count}"), s, got, exp);
        }
    }
}

#[test]
fn diff_open_polylines_hard_and_soft() {
    let profile = load_profile();
    let mut rng = Rng::new(0xD1FF_0003);
    let bx = 188_500_000;
    let by = 140_000_000;

    let polylines = [
        vec![],
        vec![RawCoord::new(bx, by)],
        vec![RawCoord::new(bx, by), RawCoord::new(bx + 5_000, by)],
        vec![
            RawCoord::new(bx, by),
            RawCoord::new(bx + 2_000, by),
            RawCoord::new(bx + 2_000, by), // zero-length edge
            RawCoord::new(bx + 2_000, by + 3_000),
            RawCoord::new(bx + 6_000, by + 7_000),
        ],
        (0..24)
            .map(|i| {
                RawCoord::new(
                    bx + i * 500 + rng.range_i32(-200, 200),
                    by + rng.range_i32(-3_000, 3_000),
                )
            })
            .collect(),
    ];

    let mut areas = Vec::new();
    for (idx, pts) in polylines.iter().enumerate() {
        let poly = NogoPolygon {
            points: pts.clone(),
            closed: false,
        };
        let opoly = OracleNogoPolygon {
            points: pts.clone(),
            closed: false,
        };
        for s in 0..80 {
            let (x1, y1, x2, y2) = if pts.len() >= 2 && s < 20 {
                let a = pts[s % (pts.len() - 1)];
                let b = pts[(s % (pts.len() - 1)) + 1];
                match s % 5 {
                    0 => (a.ilon, a.ilat, b.ilon, b.ilat), // exact collinear
                    1 => (b.ilon, b.ilat, a.ilon, a.ilat), // reversed collinear
                    2 => (a.ilon - 100, a.ilat, a.ilon, a.ilat), // single shared endpoint
                    3 => (a.ilon, a.ilat + 1, b.ilon, b.ilat + 1), // 1-unit near miss
                    _ => (a.ilon - 200, a.ilat - 200, b.ilon + 200, b.ilat + 200),
                }
            } else {
                let x1 = bx + rng.range_i32(-2_000, 14_000);
                let y1 = by + rng.range_i32(-4_000, 9_000);
                let x2 = x1 + rng.range_i32(-4_000, 4_000);
                let y2 = y1 + rng.range_i32(-4_000, 4_000);
                (x1, y1, x2, y2)
            };
            assert_eq!(
                poly.is_on_polyline(i64::from(x1), i64::from(y1)),
                opoly.is_on_polyline(i64::from(x1), i64::from(y1)),
                "polyline[{idx}] is_on_polyline"
            );
            assert_eq!(
                poly.intersects(x1, y1, x2, y2),
                opoly.intersects(x1, y1, x2, y2),
                "polyline[{idx}] intersects"
            );
            let d_got = poly.distance_within_polygon(x1, y1, x2, y2);
            let d_exp = opoly.distance_within_polygon(x1, y1, x2, y2);
            assert_eq!(d_got.to_bits(), d_exp.to_bits(), "polyline[{idx}] dist");
        }
        areas.push(NogoArea::polygon(
            format!("ls{idx}"),
            pts.clone(),
            false,
            Some(2.5 + idx as f64),
        ));
        areas.push(NogoArea::polygon(
            format!("lh{idx}"),
            pts.clone(),
            false,
            None,
        ));
    }

    // 10 polylines -> triggers grid (> 8)
    let (mut ctx, mut octx) = make_pair(&profile, areas);
    for s in 0..300 {
        let x1 = bx + rng.range_i32(-2_000, 14_000);
        let y1 = by + rng.range_i32(-4_000, 9_000);
        let x2 = x1 + rng.range_i32(-4_000, 4_000);
        let y2 = y1 + rng.range_i32(-4_000, 4_000);
        let init = if s % 5 == 0 { -1.0 } else { 3.0 };
        let got = ctx.calc_distance(x1, y1, x2, y2, init);
        let exp = octx.calc_distance(x1, y1, x2, y2, init);
        assert_eval_eq("polylines_batch", s, got, exp);
    }
}

#[test]
fn diff_extreme_i32_coords_i64_to_i128_fallback() {
    let mut rng = Rng::new(0xD1FF_0004);
    let extremes = [
        i32::MIN,
        i32::MIN + 1,
        -1_500_000_000,
        -1_000_000_002,
        -1,
        0,
        1,
        1_000_000_002,
        1_500_000_000,
        i32::MAX - 1,
        i32::MAX,
    ];

    // 1. Direct is_on_line with extreme i64 values overflowing i64 products
    let i64_vals = [
        -(1_i64 << 61),
        -(1_i64 << 40),
        -(1_i64 << 32),
        -500_000_001,
        -1,
        0,
        1,
        500_000_001,
        1_i64 << 32,
        1_i64 << 40,
        1_i64 << 61,
    ];
    for t in 0..500 {
        let p0x = i64_vals[(rng.next_u64() as usize) % i64_vals.len()];
        let p0y = i64_vals[(rng.next_u64() as usize) % i64_vals.len()];
        let p1x = i64_vals[(rng.next_u64() as usize) % i64_vals.len()];
        let p1y = i64_vals[(rng.next_u64() as usize) % i64_vals.len()];
        let (px, py) = if t % 3 == 0 {
            // Exact midpoint
            (p0x / 2 + p1x / 2, p0y / 2 + p1y / 2)
        } else if t % 3 == 1 {
            // 1-unit perturbed midpoint
            (p0x / 2 + p1x / 2 + 1, p0y / 2 + p1y / 2)
        } else {
            (
                i64_vals[(rng.next_u64() as usize) % i64_vals.len()],
                i64_vals[(rng.next_u64() as usize) % i64_vals.len()],
            )
        };
        assert_eq!(
            is_on_line(px, py, p0x, p0y, p1x, p1y),
            oracle::is_on_line(px, py, p0x, p0y, p1x, p1y),
            "is_on_line extreme t={t} ({px},{py}) on ({p0x},{p0y})-({p1x},{p1y})"
        );
    }

    // 2. Direct NogoPolygon primitives across i32::MIN..=i32::MAX (bypasses i32-sub distance())
    for trial in 0..400 {
        let closed = trial % 2 == 0;
        let npts = 3 + (trial % 4);
        let pts: Vec<RawCoord> = (0..npts)
            .map(|_| {
                let x = extremes[(rng.next_u64() as usize) % extremes.len()];
                let y = extremes[(rng.next_u64() as usize) % extremes.len()];
                RawCoord::new(x, y)
            })
            .collect();
        let poly = NogoPolygon {
            points: pts.clone(),
            closed,
        };
        let opoly = OracleNogoPolygon {
            points: pts,
            closed,
        };
        for _ in 0..5 {
            let x1 = extremes[(rng.next_u64() as usize) % extremes.len()];
            let y1 = extremes[(rng.next_u64() as usize) % extremes.len()];
            let x2 = extremes[(rng.next_u64() as usize) % extremes.len()];
            let y2 = extremes[(rng.next_u64() as usize) % extremes.len()];

            assert_eq!(
                poly.is_within(i64::from(x1), i64::from(y1)),
                opoly.is_within(i64::from(x1), i64::from(y1)),
                "extreme is_within trial={trial}"
            );
            assert_eq!(
                poly.is_on_polyline(i64::from(x1), i64::from(y1)),
                opoly.is_on_polyline(i64::from(x1), i64::from(y1)),
                "extreme is_on_polyline trial={trial}"
            );
            assert_eq!(
                poly.intersects(x1, y1, x2, y2),
                opoly.intersects(x1, y1, x2, y2),
                "extreme intersects trial={trial}"
            );
        }
    }
}

#[test]
fn diff_calc_distance_with_active_target_snapping() {
    let profile = load_profile();
    let mut rng = Rng::new(0xD1FF_0005);
    let bx = 188_500_000;
    let by = 140_000_000;

    let mut nogos = Vec::new();
    for i in 0..30 {
        let cx = bx + rng.range_i32(-20_000, 20_000);
        let cy = by + rng.range_i32(-20_000, 20_000);
        let w = if i % 3 == 0 { None } else { Some(rng.range_f64(1.0, 5.0)) };
        nogos.push(NogoArea::circle(
            format!("sc{i}"),
            RawCoord::new(cx, cy),
            rng.range_f64(100.0, 400.0),
            w,
        ));
    }
    for i in 0..20 {
        let cx = bx + rng.range_i32(-20_000, 20_000);
        let cy = by + rng.range_i32(-20_000, 20_000);
        let pts = vec![
            RawCoord::new(cx - 2_000, cy - 2_000),
            RawCoord::new(cx + 2_000, cy - 2_000),
            RawCoord::new(cx + 2_000, cy + 2_000),
            RawCoord::new(cx - 2_000, cy + 2_000),
        ];
        let w = if i % 2 == 0 { None } else { Some(2.5) };
        nogos.push(NogoArea::polygon(format!("sp{i}"), pts, i % 5 != 0, w));
    }

    let (mut ctx, mut octx) = make_pair(&profile, nogos);

    for t in 0..200 {
        let x1 = bx + rng.range_i32(-20_000, 20_000);
        let y1 = by + rng.range_i32(-20_000, 20_000);
        let (x2, y2) = if t % 15 == 0 {
            (x1, y1) // coincident zero-length snap
        } else {
            (
                x1 + rng.range_i32(-8_000, 8_000),
                y1 + rng.range_i32(-8_000, 8_000),
            )
        };
        let target = SegmentTarget {
            coord: RawCoord::new(
                (x1 + x2) / 2 + rng.range_i32(-400, 400),
                (y1 + y2) / 2 + rng.range_i32(-400, 400),
            ),
            radius: rng.range_f64(100.0, 500.0),
        };
        let pending = if t % 3 == 0 {
            Some(SegmentTarget {
                coord: RawCoord::new(x2, y2),
                radius: 250.0,
            })
        } else {
            None
        };
        let is_ep = rng.bool();
        ctx.set_waypoint(target.clone(), pending.clone(), is_ep);
        octx.set_waypoint(target, pending, is_ep);

        let init_cost = if t % 4 == 0 { 15.0 } else { 0.0 };
        let got = ctx.calc_distance(x1, y1, x2, y2, init_cost);
        let exp = octx.calc_distance(x1, y1, x2, y2, init_cost);
        assert_eval_eq("snap_probe_1", t, got, exp);
        assert_eq!(ctx.start_matched, octx.start_matched);
        assert_eq!(
            ctx.start_match_radius.to_bits(),
            octx.start_match_radius.to_bits()
        );

        if got.shortest_match && !is_ep && ctx.check_pending_endpoint() {
            assert!(octx.check_pending_endpoint());
            let got2 = ctx.calc_distance(
                got.shortest_coord.ilon,
                got.shortest_coord.ilat,
                x2,
                y2,
                0.0,
            );
            let exp2 = octx.calc_distance(
                exp.shortest_coord.ilon,
                exp.shortest_coord.ilat,
                x2,
                y2,
                0.0,
            );
            assert_eval_eq("snap_probe_2", t, got2, exp2);
        }
        ctx.unset_waypoint();
        octx.unset_waypoint();
    }
}

#[test]
fn diff_snapped_long_segment_circle_bbox_parity() {
    let profile = load_profile();

    // A long vertical segment whose pre-snap midpoint (~35°N) has a smaller `kx`
    // than the post-snap truncated segment near the equator. The start waypoint
    // snap shortens the segment to the equator while `SegmentGeo` keeps the
    // pre-snap scales; circle AABB/grid shortcuts must not drop the hard circle.
    let target = SegmentTarget {
        coord: RawCoord::new(188_500_000, 90_000_500),
        radius: 100.0,
    };
    let hard_circle = NogoArea::circle(
        "snap_hard",
        RawCoord::new(188_500_950, 90_000_500),
        100.0,
        None,
    );

    {
        let (mut ctx, mut octx) = make_pair(&profile, vec![hard_circle.clone()]);
        ctx.set_waypoint(target.clone(), None, false);
        octx.set_waypoint(target.clone(), None, false);
        let got = ctx.calc_distance(188_500_000, 160_000_000, 188_500_000, 90_000_000, 0.0);
        let exp = octx.calc_distance(188_500_000, 160_000_000, 188_500_000, 90_000_000, 0.0);
        assert_eval_eq("long_snap_hard", 0, got, exp);
        assert_eq!(got.nogo_cost, -1.0, "hard circle must still be detected");
    }

    // Same scenario with enough circles to build and query the spatial grid.
    let mut nogos = vec![hard_circle];
    for i in 0..23 {
        let cx = 188_503_500 + i * 700;
        let cy = 90_000_500 + (i % 5) * 400;
        nogos.push(NogoArea::circle(
            format!("snap_grid_{i}"),
            RawCoord::new(cx, cy),
            120.0,
            Some(1.0 + i as f64 * 0.25),
        ));
    }
    {
        let (mut ctx, mut octx) = make_pair(&profile, nogos);
        ctx.set_waypoint(target.clone(), None, false);
        octx.set_waypoint(target.clone(), None, false);
        for round in 0..4 {
            let got = ctx.calc_distance(
                188_500_000,
                160_000_000,
                188_500_000,
                90_000_000 - round * 1_000,
                0.0,
            );
            let exp = octx.calc_distance(
                188_500_000,
                160_000_000,
                188_500_000,
                90_000_000 - round * 1_000,
                0.0,
            );
            assert_eval_eq("long_snap_grid", round as usize, got, exp);
            assert_eq!(got.nogo_cost, -1.0, "hard circle must still be detected");
        }
    }
}

#[test]
fn diff_negative_weights_and_negative_accumulated_cost() {
    let profile = load_profile();
    let bx = 188_500_000;
    let by = 90_000_000;

    // Negative soft weights must stop accumulating once the running cost goes negative.
    for &count in &[2usize, 12] {
        let mut nogos = Vec::new();
        for i in 0..count {
            let cx = bx - 1_000 + i as i32 * 250;
            let r = 600.0 + i as f64 * 25.0;
            let w = if i % 2 == 0 {
                Some(-1.5 - i as f64 * 0.1)
            } else {
                Some(2.0)
            };
            nogos.push(NogoArea::circle(
                format!("neg_{i}"),
                RawCoord::new(cx, by),
                r,
                w,
            ));
        }
        let (mut ctx, mut octx) = make_pair(&profile, nogos);
        for t in 0..40 {
            let x1 = bx - 2_000 + t * 10;
            let x2 = x1 + 3_000 + (t % 7) * 300;
            let init = if t % 3 == 0 { 5.0 } else { 0.0 };
            let got = ctx.calc_distance(x1, by, x2, by + (t % 5) * 40, init);
            let exp = octx.calc_distance(x1, by, x2, by + (t % 5) * 40, init);
            assert_eval_eq(&format!("neg_soft_{count}"), t as usize, got, exp);
        }
    }

    // Negative initial accumulator must still detect hard nogos but skip soft ones.
    let hard = NogoArea::circle(
        "neg_init_hard",
        RawCoord::new(bx, by),
        500.0,
        None,
    );
    let soft = NogoArea::circle(
        "neg_init_soft",
        RawCoord::new(bx + 300, by),
        500.0,
        Some(2.0),
    );
    for nogos in [vec![soft.clone()], vec![hard.clone(), soft]] {
        let (mut ctx, mut octx) = make_pair(&profile, nogos);
        for &init in &[-0.5, -1.0, f64::NAN] {
            let got = ctx.calc_distance(bx - 1_000, by, bx + 1_000, by, init);
            let exp = octx.calc_distance(bx - 1_000, by, bx + 1_000, by, init);
            assert_eval_eq("neg_init", 0, got, exp);
        }
    }
}

#[test]
fn diff_clean_and_restore_nogo_list_lifecycle() {
    let profile = load_profile();
    let mut rng = Rng::new(0xD1FF_0006);
    let bx = 188_500_000;
    let by = 140_000_000;

    let mut nogos = Vec::new();
    for i in 0..50 {
        let cx = bx + rng.range_i32(-30_000, 30_000);
        let cy = by + rng.range_i32(-30_000, 30_000);
        let r = if i == 0 {
            0.0
        } else if i == 1 {
            -5.0
        } else {
            rng.range_f64(80.0, 500.0)
        };
        let w = if i % 2 == 0 { None } else { Some(rng.range_f64(0.5, 6.0)) };
        nogos.push(NogoArea::circle(format!("lc{i}"), RawCoord::new(cx, cy), r, w));
    }
    for i in 0..40 {
        let cx = bx + rng.range_i32(-30_000, 30_000);
        let cy = by + rng.range_i32(-30_000, 30_000);
        let mut pts = Vec::with_capacity(12);
        for k in 0..12 {
            let ang = (k as f64) * std::f64::consts::TAU / 12.0;
            let rad = if k % 2 == 0 { 3_500.0 } else { 1_500.0 };
            pts.push(RawCoord::new(
                cx + (rad * ang.cos()).round() as i32,
                cy + (rad * ang.sin()).round() as i32,
            ));
        }
        let w = if i % 3 == 0 { None } else { Some(rng.range_f64(1.0, 5.0)) };
        nogos.push(NogoArea::polygon(format!("lp{i}"), pts, true, w));
    }
    for i in 0..10 {
        let cx = bx + rng.range_i32(-30_000, 30_000);
        let cy = by + rng.range_i32(-30_000, 30_000);
        let pts = vec![
            RawCoord::new(cx - 2_000, cy),
            RawCoord::new(cx, cy + 1_500),
            RawCoord::new(cx + 2_000, cy),
        ];
        nogos.push(NogoArea::polygon(
            format!("ll{i}"),
            pts,
            false,
            if i % 2 == 0 { None } else { Some(4.0) },
        ));
    }

    let (mut ctx, mut octx) = make_pair(&profile, nogos.clone());

    for leg in 0..80 {
        let mut wps = Vec::new();
        let n_wps = 1 + (leg % 3);
        for w_idx in 0..n_wps {
            let wp = if (leg + w_idx) % 3 == 0 {
                nogos[(leg * 7 + w_idx) % nogos.len()].center
            } else {
                RawCoord::new(
                    bx + rng.range_i32(-35_000, 35_000),
                    by + rng.range_i32(-35_000, 35_000),
                )
            };
            wps.push(wp);
        }

        ctx.clean_nogo_list(&wps);
        octx.clean_nogo_list(&wps);

        for p in 0..20 {
            let x1 = bx + rng.range_i32(-35_000, 35_000);
            let y1 = by + rng.range_i32(-35_000, 35_000);
            let x2 = x1 + rng.range_i32(-6_000, 6_000);
            let y2 = y1 + rng.range_i32(-6_000, 6_000);
            let got = ctx.calc_distance(x1, y1, x2, y2, 0.0);
            let exp = octx.calc_distance(x1, y1, x2, y2, 0.0);
            assert_eval_eq(&format!("lifecycle_cleaned_leg{leg}"), p, got, exp);
        }

        ctx.restore_nogo_list();
        octx.restore_nogo_list();

        for p in 0..10 {
            let x1 = bx + rng.range_i32(-35_000, 35_000);
            let y1 = by + rng.range_i32(-35_000, 35_000);
            let x2 = x1 + rng.range_i32(-6_000, 6_000);
            let y2 = y1 + rng.range_i32(-6_000, 6_000);
            let got = ctx.calc_distance(x1, y1, x2, y2, 0.0);
            let exp = octx.calc_distance(x1, y1, x2, y2, 0.0);
            assert_eval_eq(&format!("lifecycle_restored_leg{leg}"), p, got, exp);
        }
    }
}

#[test]
fn diff_large_split_denominator_midpoints() {
    // Construct large-span coprime diagonal edges so da * db * 2 > 10^18 (MAX_EXACT_DEN)
    let bx = 100_000_000i32;
    let by = 50_000_000i32;
    let pts = vec![
        RawCoord::new(bx, by),
        RawCoord::new(bx + 100_000_007, by + 30_000_001),
        RawCoord::new(bx + 100_000_009, by + 70_000_003),
        RawCoord::new(bx + 50_000_017, by + 40_000_009),
        RawCoord::new(bx + 30_000_023, by + 80_000_011),
        RawCoord::new(bx - 10_000_003, by + 50_000_017),
    ];
    let poly = NogoPolygon {
        points: pts.clone(),
        closed: true,
    };
    let opoly = OracleNogoPolygon {
        points: pts,
        closed: true,
    };

    let segs = [
        (bx - 20_000_000, by + 10_000_003, bx + 120_000_003, by + 75_000_019),
        (bx + 120_000_003, by + 75_000_019, bx - 20_000_000, by + 10_000_003),
        (bx - 5_000_000, by + 20_000_007, bx + 110_000_009, by + 60_000_013),
    ];
    for (i, &(x1, y1, x2, y2)) in segs.iter().enumerate() {
        let got = poly.distance_within_polygon(x1, y1, x2, y2);
        let exp = opoly.distance_within_polygon(x1, y1, x2, y2);
        assert_eq!(
            got.to_bits(),
            exp.to_bits(),
            "large_den[{i}]: got={got} exp={exp}"
        );
    }
}

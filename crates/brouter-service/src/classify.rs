//! Request-only cheap/expensive classification for express-lane admission.
//!
//! Thresholds come from the warm route suite (1,528 requests): with these limits 416 (27.2%)
//! are classified express, their p95/p99/max is 0.33/0.49/0.63 s. Long routes stay on the
//! normal lane, so a misclassified express job can only occupy the single spare permit and
//! never delays normal jobs beyond today's behaviour. Short alternative routes (42, max 0.84 s)
//! stay normal to keep the bound tight.

use brouter_core::{EngineMode, RoutingRequest};
use brouter_util::geo::distance;

use crate::worker::JobClass;

/// Maximum summed beeline distance (metres) between consecutive routing waypoints.
pub const EXPRESS_MAX_BEELINE_M: f64 = 5_000.0;
/// Maximum number of waypoints for a multi-leg routing request.
pub const EXPRESS_MAX_WAYPOINTS: usize = 8;
/// Maximum number of points in a `GetElev`/`GetInfo` request.
pub const EXPRESS_MAX_POINT_QUERY_POINTS: usize = 5;
/// Maximum roundtrip radius (metres) before it counts as a full route.
pub const EXPRESS_MAX_ROUNDTRIP_DISTANCE_M: f64 = 2_000.0;

/// Classifies a parsed request from its parameters alone, before any routing work starts.
#[must_use]
pub fn classify_route_request(req: &RoutingRequest) -> JobClass {
    match req.engine_mode {
        EngineMode::Routing => {
            if req.alternative_idx > 0
                || !(2..=EXPRESS_MAX_WAYPOINTS).contains(&req.waypoints.len())
            {
                return JobClass::Normal;
            }
            let beeline_m: f64 = req
                .waypoints
                .windows(2)
                .map(|pair| {
                    let a = pair[0].coord;
                    let b = pair[1].coord;
                    distance(a.ilon, a.ilat, b.ilon, b.ilat)
                })
                .sum();
            if beeline_m < EXPRESS_MAX_BEELINE_M {
                JobClass::Express
            } else {
                JobClass::Normal
            }
        }
        EngineMode::Roundtrip => {
            let radius = req.roundtrip_distance_m.unwrap_or(1_500.0);
            if req.waypoints.len() == 1
                && req.nogos.is_empty()
                && req.alternative_idx == 0
                && radius.is_finite()
                && (0.0..=EXPRESS_MAX_ROUNDTRIP_DISTANCE_M).contains(&radius)
            {
                JobClass::Express
            } else {
                JobClass::Normal
            }
        }
        EngineMode::GetElev | EngineMode::GetInfo => {
            if (1..=EXPRESS_MAX_POINT_QUERY_POINTS).contains(&req.waypoints.len()) {
                JobClass::Express
            } else {
                JobClass::Normal
            }
        }
        EngineMode::Seed => JobClass::Normal,
    }
}

/// Classifies a single point-info batch (`GetElev`/`GetInfo`) by point count.
#[must_use]
pub fn classify_point_query(points: usize) -> JobClass {
    if (1..=EXPRESS_MAX_POINT_QUERY_POINTS).contains(&points) {
        JobClass::Express
    } else {
        JobClass::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_core::{NogoArea, WaypointInput};
    use brouter_util::RawCoord;

    fn request(engine_mode: EngineMode, lonlats: &[(f64, f64)]) -> RoutingRequest {
        let waypoints = lonlats
            .iter()
            .enumerate()
            .map(|(i, &(lon, lat))| {
                WaypointInput::from_coord(format!("w{i}"), RawCoord::from_lon_lat(lon, lat))
            })
            .collect();
        let mut req = RoutingRequest::new(waypoints);
        req.engine_mode = engine_mode;
        req
    }

    #[test]
    fn short_routes_use_the_express_lane() {
        // ~2 km
        assert_eq!(
            classify_route_request(&request(
                EngineMode::Routing,
                &[(8.72, 50.00), (8.73, 50.01)]
            )),
            JobClass::Express
        );
        // ~20 km is a normal job
        assert_eq!(
            classify_route_request(&request(
                EngineMode::Routing,
                &[(8.72, 50.00), (8.87, 50.10)]
            )),
            JobClass::Normal
        );
    }

    #[test]
    fn multi_leg_beeline_sum_and_waypoint_cap() {
        // Three ~1.5 km legs, summed under 5 km.
        assert_eq!(
            classify_route_request(&request(
                EngineMode::Routing,
                &[(8.72, 50.00), (8.74, 50.00), (8.76, 50.00)]
            )),
            JobClass::Express
        );
        // Many waypoints are normal even when they zig-zag within the limit.
        let many: Vec<(f64, f64)> = (0..=EXPRESS_MAX_WAYPOINTS)
            .map(|i| (8.72 + f64::from(i as u32) * 1e-4, 50.0))
            .collect();
        assert_eq!(
            classify_route_request(&request(EngineMode::Routing, &many)),
            JobClass::Normal
        );
    }

    #[test]
    fn alternatives_and_nogos_follow_the_measured_costs() {
        let mut req = request(EngineMode::Routing, &[(8.72, 50.00), (8.73, 50.01)]);
        req.alternative_idx = 1;
        assert_eq!(classify_route_request(&req), JobClass::Normal);

        let mut req = request(EngineMode::Routing, &[(8.72, 50.00), (8.73, 50.01)]);
        req.nogos.push(NogoArea::circle(
            "nogo0".to_owned(),
            RawCoord::from_lon_lat(8.725, 50.005),
            100.0,
            Some(1.0),
        ));
        assert_eq!(classify_route_request(&req), JobClass::Express);
    }

    #[test]
    fn point_queries_are_express_only_for_few_points() {
        let few = vec![(8.72, 50.00), (8.73, 50.01)];
        assert_eq!(
            classify_route_request(&request(EngineMode::GetElev, &few)),
            JobClass::Express
        );
        assert_eq!(
            classify_route_request(&request(EngineMode::GetInfo, &few)),
            JobClass::Express
        );
        assert_eq!(classify_point_query(3), JobClass::Express);
        assert_eq!(
            classify_point_query(EXPRESS_MAX_POINT_QUERY_POINTS + 1),
            JobClass::Normal
        );
        let many = vec![(8.72, 50.00); EXPRESS_MAX_POINT_QUERY_POINTS + 1];
        assert_eq!(
            classify_route_request(&request(EngineMode::GetElev, &many)),
            JobClass::Normal
        );
    }

    #[test]
    fn roundtrips_are_classified_by_radius_and_nogos() {
        let mut req = request(EngineMode::Roundtrip, &[(8.72, 50.00)]);
        req.roundtrip_distance_m = Some(1_500.0);
        assert_eq!(classify_route_request(&req), JobClass::Express);
        req.roundtrip_distance_m = Some(5_000.0);
        assert_eq!(classify_route_request(&req), JobClass::Normal);

        let mut req = request(EngineMode::Roundtrip, &[(8.72, 50.00)]);
        req.roundtrip_distance_m = Some(1_500.0);
        req.nogos.push(NogoArea::circle(
            "nogo0".to_owned(),
            RawCoord::from_lon_lat(8.725, 50.005),
            100.0,
            Some(1.0),
        ));
        assert_eq!(classify_route_request(&req), JobClass::Normal);
    }
}

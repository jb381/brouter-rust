//! Client-side data enrichment modules for BRouter Web UI:
//! - OpenStreetMap POIs via Geofabrik Postpass (primary) with continent-aware Overpass fallback & caching
//! - Route weather & headwind/tailwind analysis via Open-Meteo Forecast API
//! - Pure-Rust offline NOAA solar sunrise/sunset calculator for daylight warnings

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use gloo_net::http::Request;
use serde::{Deserialize, Serialize};

use crate::api::{ComputedRoute, RoutePoint, haversine_m};

mod places;
pub use places::{FoundPlaces, PoiSearch, PoiSearchScope, fetch_osm_pois};

struct PoiCategoryMeta {
    id: &'static str,
    label: &'static str,
    short_label: &'static str,
    color: &'static str,
    badge_char: &'static str,
}

/// Curated OpenStreetMap POI categories tailored to cycling, bikepacking, and hiking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoiCategory {
    Bike,
    Water,
    FoodShop,
    Lodging,
    Cafe,
    Transport,
    Shelter,
}

impl PoiCategory {
    pub const ALL: [Self; 7] = [
        Self::Bike,
        Self::Water,
        Self::FoodShop,
        Self::Lodging,
        Self::Cafe,
        Self::Transport,
        Self::Shelter,
    ];

    const fn meta(self) -> PoiCategoryMeta {
        match self {
            Self::Bike => PoiCategoryMeta { id: "bike", label: "Bike & repair", short_label: "Bike", color: "#2563eb", badge_char: "B" },
            Self::Water => PoiCategoryMeta { id: "water", label: "Drinking water", short_label: "Water", color: "#0369a1", badge_char: "W" },
            Self::FoodShop => PoiCategoryMeta { id: "food_shop", label: "Shops & bakeries", short_label: "Shop", color: "#15803d", badge_char: "S" },
            Self::Lodging => PoiCategoryMeta { id: "lodging", label: "Hotels & camp", short_label: "Stay", color: "#7c3aed", badge_char: "H" },
            Self::Cafe => PoiCategoryMeta { id: "cafe", label: "Cafés & food", short_label: "Café", color: "#b45309", badge_char: "C" },
            Self::Transport => PoiCategoryMeta { id: "transport", label: "Train stations", short_label: "Rail", color: "#475569", badge_char: "T" },
            Self::Shelter => PoiCategoryMeta { id: "shelter", label: "Toilets & shelter", short_label: "Rest", color: "#0f766e", badge_char: "R" },
        }
    }

    pub const fn id(self) -> &'static str { self.meta().id }
    pub const fn label(self) -> &'static str { self.meta().label }
    pub const fn short_label(self) -> &'static str { self.meta().short_label }
    pub const fn color(self) -> &'static str { self.meta().color }
    pub const fn badge_char(self) -> &'static str { self.meta().badge_char }
}

/// Geographic bounding box (`south <= north`, `west <= east`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MapBounds {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

impl MapBounds {
    pub fn is_valid(&self) -> bool {
        self.south.is_finite()
            && self.west.is_finite()
            && self.north.is_finite()
            && self.east.is_finite()
            && self.south < self.north
            && self.west < self.east
    }

    pub fn area_deg_sq(&self) -> f64 {
        ((self.north - self.south).max(0.0)) * ((self.east - self.west).max(0.0))
    }

    fn touches(&self, other: &Self) -> bool {
        self.south <= other.north
            && other.south <= self.north
            && self.west <= other.east
            && other.west <= self.east
    }
}

/// Enriched OpenStreetMap Point of Interest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsmPoi {
    pub id: String,
    pub category: PoiCategory,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub detail: Option<String>,
    pub opening_hours: Option<String>,
    pub website: Option<String>,
    pub phone: Option<String>,
    pub osm_url: String,
    pub route_dist_m: Option<f64>,
    pub off_route_m: Option<f64>,
}

/// User-pinned POI included on the map and exported via `/brouter?pois=...` and Offline WASM GPX/GeoJSON/KML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinnedPoi {
    pub id: String,
    pub name: String,
    pub lon: f64,
    pub lat: f64,
    pub category: PoiCategory,
}

impl PinnedPoi {
    pub fn from_osm(poi: &OsmPoi) -> Self {
        Self {
            id: poi.id.clone(),
            name: poi.name.clone(),
            lon: poi.lon,
            lat: poi.lat,
            category: poi.category,
        }
    }

    /// Sanitizes POI name for BRouter's `lon,lat,name|...` wire format (no `|` or `,` separators).
    pub fn sanitized_wire_name(&self) -> String {
        let cleaned: String = self
            .name
            .chars()
            .map(|c| match c {
                '|' | ',' | '\r' | '\n' => ' ',
                other => other,
            })
            .collect();
        let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            self.category.short_label().to_owned()
        } else {
            trimmed
        }
    }
}

/// Wind component breakdown relative to rider travel direction.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindEffect {
    /// Positive = tailwind (pushing rider forward), negative = headwind (opposing rider).
    pub tailwind_kmh: f64,
    /// Absolute crosswind speed (km/h).
    pub crosswind_kmh: f64,
    /// Relative angle label ("Tailwind", "Headwind", "Crosswind", "Calm").
    pub kind: WindKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindKind {
    Tailwind,
    Headwind,
    Crosswind,
    Calm,
}

impl WindKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tailwind => "Tailwind",
            Self::Headwind => "Headwind",
            Self::Crosswind => "Crosswind",
            Self::Calm => "Calm",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::Tailwind => "#15803d",
            Self::Headwind => "#dc2626",
            Self::Crosswind => "#d97706",
            Self::Calm => "#64748b",
        }
    }
}

/// Sampled weather checkpoint along a computed route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherCheckpoint {
    pub lat: f64,
    pub lon: f64,
    pub dist_m: f64,
    pub eta_utc_secs: i64,
    pub temp_c: f64,
    pub precip_prob_pct: u8,
    pub wind_speed_kmh: f64,
    pub wind_from_deg: f64,
    pub weather_code: u16,
    pub wind_effect: WindEffect,
}

/// Aggregated weather summary for a route departure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteWeatherReport {
    pub checkpoints: Vec<WeatherCheckpoint>,
    pub min_temp_c: f64,
    pub max_temp_c: f64,
    pub max_precip_prob_pct: u8,
    pub avg_tailwind_kmh: f64,
    pub avg_wind_speed_kmh: f64,
}

impl RouteWeatherReport {
    pub fn overall_wind_kind(&self) -> WindKind {
        if self.avg_wind_speed_kmh < 5.0 {
            WindKind::Calm
        } else if self.avg_tailwind_kmh >= 3.0 {
            WindKind::Tailwind
        } else if self.avg_tailwind_kmh <= -3.0 {
            WindKind::Headwind
        } else {
            WindKind::Crosswind
        }
    }
}

/// Solar sunrise & sunset times in minutes past 00:00 UTC for a given date and coordinate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SunTimesUtc {
    pub sunrise_min_utc: Option<f64>,
    pub sunset_min_utc: Option<f64>,
    pub polar_day: bool,
    pub polar_night: bool,
}

/// Offline daylight assessment for a route starting at `departure_utc_secs` with `duration_s`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DaylightAssessment {
    pub departure_utc_secs: i64,
    pub eta_utc_secs: i64,
    pub sunrise_utc_secs: Option<i64>,
    pub sunset_utc_secs: Option<i64>,
    pub polar_day: bool,
    pub polar_night: bool,
    pub starts_before_sunrise: bool,
    pub finishes_after_sunset: bool,
    /// Positive = minutes of daylight margin left at finish; negative = minutes riding after sunset.
    pub sunset_margin_min: Option<i64>,
}

// ---------------------------------------------------------------------------
// Geometry & Math Helpers
// ---------------------------------------------------------------------------

/// Forward azimuth bearing in degrees `[0, 360)` from point 1 to point 2.
pub fn initial_bearing_deg(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let y = dlambda.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlambda.cos();
    y.atan2(x).to_degrees().rem_euclid(360.0)
}

/// Computes tailwind (+) / headwind (-) and crosswind components relative to travel bearing.
///
/// Meteorological convention: `wind_from_deg` is the azimuth the wind blows **from**
/// (e.g., `0°` = North wind blowing toward South). Riding North (`0°`) into a North wind (`0°`)
/// yields a pure headwind (`tailwind_kmh = -wind_speed_kmh`).
pub fn compute_wind_effect(
    travel_bearing_deg: f64,
    wind_from_deg: f64,
    wind_speed_kmh: f64,
) -> WindEffect {
    let speed = wind_speed_kmh.max(0.0);
    if speed < 5.0 {
        return WindEffect {
            tailwind_kmh: 0.0,
            crosswind_kmh: 0.0,
            kind: WindKind::Calm,
        };
    }
    let delta = (travel_bearing_deg - wind_from_deg).to_radians();
    // cos(0) = +1 when riding directly into the wind -> headwind -> negative tailwind
    let tailwind_kmh = -speed * delta.cos();
    let crosswind_kmh = (speed * delta.sin()).abs();
    let kind = if tailwind_kmh >= 3.0 && tailwind_kmh.abs() >= crosswind_kmh * 0.6 {
        WindKind::Tailwind
    } else if tailwind_kmh <= -3.0 && tailwind_kmh.abs() >= crosswind_kmh * 0.6 {
        WindKind::Headwind
    } else {
        WindKind::Crosswind
    };
    WindEffect {
        tailwind_kmh,
        crosswind_kmh,
        kind,
    }
}

/// Maps WMO weather interpretation codes (used by Open-Meteo) to concise human descriptions.
pub const fn wmo_weather_label(code: u16) -> &'static str {
    match code {
        0 => "Clear",
        1 => "Mostly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51 | 53 | 55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61 | 63 | 65 => "Rain",
        66 | 67 => "Freezing rain",
        71 | 73 | 75 | 77 => "Snow",
        80..=82 => "Rain showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Hail storm",
        _ => "Mixed",
    }
}

/// The same line on the map, also if it was calculated twice.
pub fn same_path(a: &ComputedRoute, b: &ComputedRoute) -> bool {
    std::ptr::eq(a, b)
        || (a.points.len() == b.points.len()
            && a.points.iter().zip(&b.points).all(|(p, q)| p.lon == q.lon && p.lat == q.lat))
}

/// Whether the areas around two routes (5 km on each side) meet.
pub fn route_areas_touch(a: &ComputedRoute, b: &ComputedRoute) -> bool {
    let area = |route: &ComputedRoute| places::route_bounds_padded(&route.points, 5000);
    area(a).zip(area(b)).is_some_and(|(a, b)| a.touches(&b))
}

/// Closest position on the course, including distances along and away from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteProjection {
    pub lon: f64,
    pub lat: f64,
    pub cum_dist_m: f64,
    pub off_route_m: f64,
}

const METERS_PER_DEG: f64 = 111_320.0;
const ROUTE_INDEX_CHUNK_SEGS: usize = 64;
const ROUTE_INDEX_MIN_POINTS: usize = 129;

#[inline]
fn wrap_lon_delta(degrees: f64) -> f64 {
    if degrees > 180.0 {
        degrees - 360.0
    } else if degrees < -180.0 {
        degrees + 360.0
    } else {
        degrees
    }
}

#[inline]
fn rem_euclid_signed_180(degrees: f64) -> f64 {
    (degrees + 180.0).rem_euclid(360.0) - 180.0
}

#[inline]
fn project_segment(
    a: &RoutePoint,
    b: &RoutePoint,
    lon: f64,
    lat: f64,
    m_per_lon: f64,
) -> (f64, f64, f64, f64) {
    // Unwrap each segment locally so a date-line crossing stays a short segment.
    let delta_lon = wrap_lon_delta(b.lon - a.lon);
    let ax = wrap_lon_delta(a.lon - lon) * m_per_lon;
    let ay = (a.lat - lat) * METERS_PER_DEG;
    let dx = delta_lon * m_per_lon;
    let dy = (b.lat - a.lat) * METERS_PER_DEG;
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq > 1e-6 {
        (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let px = ax + t * dx;
    let py = ay + t * dy;
    let d_sq = px * px + py * py;
    (d_sq, delta_lon, t, len_sq)
}

#[derive(Debug, Clone, Copy)]
struct RouteChunk {
    start_seg: usize,
    end_seg: usize,
    min_lat: f64,
    max_lat: f64,
    lon_center: f64,
    lon_half: f64,
}

impl RouteChunk {
    #[inline]
    fn min_dist_sq(&self, lon: f64, lat: f64, m_per_lon: f64) -> f64 {
        // 10 µm slack exceeds worst-case floating-point rounding across Earth-scale coordinates
        // while keeping chunk pruning effectively exact.
        const SLACK_M: f64 = 1e-5;
        let dlat = if lat < self.min_lat {
            self.min_lat - lat
        } else if lat > self.max_lat {
            lat - self.max_lat
        } else {
            0.0
        };
        let dlon = if self.lon_half.is_infinite() {
            0.0
        } else {
            (rem_euclid_signed_180(self.lon_center - lon).abs() - self.lon_half).max(0.0)
        };
        let dx = (dlon * m_per_lon - SLACK_M).max(0.0);
        let dy = (dlat * METERS_PER_DEG - SLACK_M).max(0.0);
        dx * dx + dy * dy
    }
}

/// Chunked bounding-box spatial index (~64 segments/chunk) for batch route projections.
/// Guarantees bit-exact parity with [`project_onto_route`], including antimeridian wrap and ties.
#[derive(Debug)]
pub struct RouteProjectionIndex<'a> {
    points: &'a [RoutePoint],
    chunks: Vec<RouteChunk>,
}

impl<'a> RouteProjectionIndex<'a> {
    pub fn new(points: &'a [RoutePoint]) -> Self {
        if points.len() < ROUTE_INDEX_MIN_POINTS {
            return Self {
                points,
                chunks: Vec::new(),
            };
        }
        let seg_count = points.len() - 1;
        let mut chunks = Vec::with_capacity(seg_count.div_ceil(ROUTE_INDEX_CHUNK_SEGS));
        let mut start_seg = 0usize;
        while start_seg < seg_count {
            let end_seg = (start_seg + ROUTE_INDEX_CHUNK_SEGS).min(seg_count);
            let p0 = &points[start_seg];
            let mut non_finite = !p0.lon.is_finite() || !p0.lat.is_finite();
            let mut min_lat = p0.lat;
            let mut max_lat = p0.lat;
            let mut u = if non_finite {
                0.0
            } else {
                rem_euclid_signed_180(p0.lon)
            };
            let mut u_min = u;
            let mut u_max = u;

            for seg in start_seg..end_seg {
                let a = &points[seg];
                let b = &points[seg + 1];
                if !b.lon.is_finite() || !b.lat.is_finite() {
                    non_finite = true;
                    break;
                }
                min_lat = min_lat.min(b.lat);
                max_lat = max_lat.max(b.lat);
                u += wrap_lon_delta(b.lon - a.lon);
                u_min = u_min.min(u);
                u_max = u_max.max(u);
            }

            let chunk = if non_finite {
                RouteChunk {
                    start_seg,
                    end_seg,
                    min_lat: f64::NEG_INFINITY,
                    max_lat: f64::INFINITY,
                    lon_center: 0.0,
                    lon_half: f64::INFINITY,
                }
            } else if u_max - u_min >= 360.0 {
                RouteChunk {
                    start_seg,
                    end_seg,
                    min_lat,
                    max_lat,
                    lon_center: 0.0,
                    lon_half: f64::INFINITY,
                }
            } else {
                RouteChunk {
                    start_seg,
                    end_seg,
                    min_lat,
                    max_lat,
                    lon_center: 0.5 * (u_min + u_max),
                    lon_half: 0.5 * (u_max - u_min),
                }
            };
            chunks.push(chunk);
            start_seg = end_seg;
        }
        Self { points, chunks }
    }

    pub fn project(&self, lon: f64, lat: f64) -> Option<RouteProjection> {
        if self.chunks.is_empty() || !lon.is_finite() || !lat.is_finite() {
            return project_onto_route(self.points, lon, lat);
        }
        let first = self.points.first()?;
        let m_per_lon = METERS_PER_DEG * lat.to_radians().cos().abs().max(0.01);

        let mut best = RouteProjection {
            lon: first.lon,
            lat: first.lat,
            cum_dist_m: first.cum_dist_m,
            off_route_m: 0.0,
        };
        let mut best_d_sq = f64::INFINITY;
        let mut best_seg_idx = usize::MAX;

        // Pass 1: find the chunk with minimum bbox distance and evaluate it first to tighten the bound.
        let mut seed_idx = 0usize;
        let mut seed_bound = f64::INFINITY;
        for (i, chunk) in self.chunks.iter().enumerate() {
            let b = chunk.min_dist_sq(lon, lat, m_per_lon);
            if b < seed_bound {
                seed_bound = b;
                seed_idx = i;
                if b == 0.0 {
                    break;
                }
            }
        }

        let eval_chunk = |chunk: &RouteChunk,
                          best: &mut RouteProjection,
                          best_d_sq: &mut f64,
                          best_seg_idx: &mut usize| {
            for seg_idx in chunk.start_seg..chunk.end_seg {
                let a = &self.points[seg_idx];
                let b = &self.points[seg_idx + 1];
                let (d_sq, delta_lon, t, _) = project_segment(a, b, lon, lat, m_per_lon);
                if d_sq < *best_d_sq || (d_sq == *best_d_sq && seg_idx < *best_seg_idx) {
                    *best_d_sq = d_sq;
                    *best_seg_idx = seg_idx;
                    best.lon = wrap_lon_delta(a.lon + t * delta_lon);
                    best.lat = a.lat + t * (b.lat - a.lat);
                    best.cum_dist_m = a.cum_dist_m + t * (b.cum_dist_m - a.cum_dist_m);
                }
            }
        };

        eval_chunk(
            &self.chunks[seed_idx],
            &mut best,
            &mut best_d_sq,
            &mut best_seg_idx,
        );

        // Pass 2: branch-and-bound scan over remaining chunks (strict `>` preserves exact ties).
        for (i, chunk) in self.chunks.iter().enumerate() {
            if i == seed_idx {
                continue;
            }
            if chunk.min_dist_sq(lon, lat, m_per_lon) > best_d_sq {
                continue;
            }
            eval_chunk(chunk, &mut best, &mut best_d_sq, &mut best_seg_idx);
        }

        best.off_route_m = best_d_sq.sqrt();
        Some(best)
    }
}

pub fn project_onto_route(points: &[RoutePoint], lon: f64, lat: f64) -> Option<RouteProjection> {
    let first = points.first()?;
    let mut best = RouteProjection {
        lon: first.lon,
        lat: first.lat,
        cum_dist_m: first.cum_dist_m,
        off_route_m: haversine_m(lon, lat, first.lon, first.lat),
    };
    if points.len() == 1 {
        return Some(best);
    }
    let m_per_lon = METERS_PER_DEG * lat.to_radians().cos().abs().max(0.01);
    let mut best_d_sq = f64::INFINITY;
    for pair in points.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let (d_sq, delta_lon, t, _) = project_segment(a, b, lon, lat, m_per_lon);
        if d_sq < best_d_sq {
            best_d_sq = d_sq;
            best.lon = wrap_lon_delta(a.lon + t * delta_lon);
            best.lat = a.lat + t * (b.lat - a.lat);
            best.cum_dist_m = a.cum_dist_m + t * (b.cum_dist_m - a.cum_dist_m);
        }
    }
    best.off_route_m = best_d_sq.sqrt();
    Some(best)
}

// ---------------------------------------------------------------------------
// Pure-Rust Offline Solar Sunrise / Sunset (NOAA approximation)
// ---------------------------------------------------------------------------

/// Converts Unix timestamp (seconds) into UTC `(year, month, day, secs_since_midnight)`.
/// Uses Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian calendar).
pub fn unix_secs_to_utc_date(ts_secs: i64) -> (i32, u32, u32, i64) {
    let days = ts_secs.div_euclid(86_400);
    let secs_in_day = ts_secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u32, d as u32, secs_in_day)
}

fn day_of_year(year: i32, month: u32, day: u32) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let offsets = if leap {
        [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335]
    } else {
        [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334]
    };
    let m_idx = (month.clamp(1, 12) - 1) as usize;
    offsets[m_idx] + day.clamp(1, 31)
}

/// Computes UTC sunrise & sunset in minutes from 00:00 UTC using the NOAA solar equations.
/// Accurate to ~1–2 minutes for latitudes within `[-65°, +65°]`.
pub fn compute_sun_times_utc(lat_deg: f64, lon_deg: f64, year: i32, month: u32, day: u32) -> SunTimesUtc {
    let doy = f64::from(day_of_year(year, month, day));
    let gamma = 2.0 * std::f64::consts::PI / 365.0 * (doy - 1.0);

    // Equation of time (minutes)
    let eqtime = 229.18
        * (0.000075
            + 0.001868 * gamma.cos()
            - 0.032077 * gamma.sin()
            - 0.014615 * (2.0 * gamma).cos()
            - 0.040849 * (2.0 * gamma).sin());

    // Solar declination (radians)
    let decl = 0.006918
        - 0.399912 * gamma.cos()
        + 0.070257 * gamma.sin()
        - 0.006758 * (2.0 * gamma).cos()
        + 0.000907 * (2.0 * gamma).sin()
        - 0.002697 * (3.0 * gamma).cos()
        + 0.00148 * (3.0 * gamma).sin();

    let lat_rad = lat_deg.clamp(-89.9, 89.9).to_radians();
    // Standard sunrise/sunset zenith angle: 90.833° (includes refraction & solar radius)
    let zenith = 90.833_f64.to_radians();
    let cos_ha = (zenith.cos() / (lat_rad.cos() * decl.cos())) - lat_rad.tan() * decl.tan();

    if cos_ha < -1.0 {
        return SunTimesUtc {
            sunrise_min_utc: None,
            sunset_min_utc: None,
            polar_day: true,
            polar_night: false,
        };
    }
    if cos_ha > 1.0 {
        return SunTimesUtc {
            sunrise_min_utc: None,
            sunset_min_utc: None,
            polar_day: false,
            polar_night: true,
        };
    }

    let ha_deg = cos_ha.acos().to_degrees();
    let sunrise_min = 720.0 - 4.0 * (lon_deg + ha_deg) - eqtime;
    let sunset_min = 720.0 - 4.0 * (lon_deg - ha_deg) - eqtime;
    SunTimesUtc {
        sunrise_min_utc: Some(sunrise_min),
        sunset_min_utc: Some(sunset_min),
        polar_day: false,
        polar_night: false,
    }
}

/// Evaluates whether a route starting at `departure_utc_secs` finishes after sunset.
pub fn evaluate_daylight(
    departure_utc_secs: i64,
    duration_s: i32,
    start: &RoutePoint,
    end: &RoutePoint,
) -> DaylightAssessment {
    let dur = i64::from(duration_s.max(0));
    let eta_utc_secs = departure_utc_secs + dur;
    // Solar dates can differ from UTC dates, especially near midnight.
    // Compare against the sunset on the departure day so overnight rides warn too.
    let sun_at = |point: &RoutePoint| {
        let solar_time = departure_utc_secs + (point.lon * 240.0).round() as i64;
        let (year, month, day, _) = unix_secs_to_utc_date(solar_time);
        let midnight = solar_time.div_euclid(86_400) * 86_400;
        (midnight, compute_sun_times_utc(point.lat, point.lon, year, month, day))
    };
    let (start_day, start_sun) = sun_at(start);
    let (end_day, end_sun) = sun_at(end);
    let sunrise_utc_secs = start_sun.sunrise_min_utc
        .map(|m| start_day + (m * 60.0).round() as i64);
    let sunset_utc_secs = end_sun.sunset_min_utc
        .map(|m| end_day + (m * 60.0).round() as i64);
    let polar_night = start_sun.polar_night || end_sun.polar_night;
    let starts_before_sunrise =
        start_sun.polar_night || sunrise_utc_secs.is_some_and(|sr| departure_utc_secs < sr);
    let finishes_after_sunset =
        end_sun.polar_night || sunset_utc_secs.is_some_and(|ss| eta_utc_secs > ss);
    let sunset_margin_min = sunset_utc_secs.map(|ss| (ss - eta_utc_secs) / 60);

    DaylightAssessment {
        departure_utc_secs,
        eta_utc_secs,
        sunrise_utc_secs,
        sunset_utc_secs,
        polar_day: start_sun.polar_day && end_sun.polar_day,
        polar_night,
        starts_before_sunrise,
        finishes_after_sunset,
        sunset_margin_min,
    }
}

/// Formats a Unix UTC timestamp in `HH:MM` given the local offset in minutes (`Date.getTimezoneOffset()` negated, i.e. UTC+2 -> +120).
pub fn format_hhmm_local(utc_secs: i64, tz_offset_east_min: i32) -> String {
    let local = utc_secs + i64::from(tz_offset_east_min) * 60;
    let secs_in_day = local.rem_euclid(86_400);
    let h = secs_in_day / 3600;
    let m = (secs_in_day % 3600) / 60;
    format!("{h:02}:{m:02}")
}

/// Formats a Unix UTC timestamp as `YYYY-MM-DDTHH:MM` for `<input type="datetime-local">`.
pub fn format_datetime_local_input(utc_secs: i64, tz_offset_east_min: i32) -> String {
    let local = utc_secs + i64::from(tz_offset_east_min) * 60;
    let (y, mo, d, secs_in_day) = unix_secs_to_utc_date(local);
    let h = secs_in_day / 3600;
    let m = (secs_in_day % 3600) / 60;
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}")
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses `YYYY-MM-DDTHH:MM` (from `<input type="datetime-local">`) into Unix UTC seconds.
pub fn parse_datetime_local_input(value: &str, tz_offset_east_min: i32) -> Option<i64> {
    let (date_part, time_part) = value.trim().split_once('T')?;
    let mut d_it = date_part.split('-');
    let year: i32 = d_it.next()?.parse().ok()?;
    let month: u32 = d_it.next()?.parse().ok()?;
    let day: u32 = d_it.next()?.parse().ok()?;
    let mut t_it = time_part.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let max_day = days_in_month(year, month);
    if max_day == 0
        || day < 1
        || day > max_day
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + hour * 3600 + min * 60;
    Some(local_secs - i64::from(tz_offset_east_min) * 60)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

// ---------------------------------------------------------------------------
// Route Weather & Wind Analysis (Open-Meteo)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeatherSampleSpec {
    pub lat: f64,
    pub lon: f64,
    pub dist_m: f64,
    pub eta_utc_secs: i64,
    pub travel_bearing_deg: f64,
}

/// Samples up to `max_samples` evenly spaced checkpoints along `route` with ETA & riding bearing.
pub fn build_weather_samples(
    route: &ComputedRoute,
    departure_utc_secs: i64,
    max_samples: usize,
) -> Vec<WeatherSampleSpec> {
    let pts = &route.points;
    if pts.len() < 2 || max_samples == 0 {
        return Vec::new();
    }
    let total_dist = pts.last().map_or(0.0, |p| p.cum_dist_m).max(1.0);
    let total_time = f64::from(route.total_time_s.max(60));
    let desired = if total_dist < 5_000.0 {
        2
    } else if total_dist < 25_000.0 {
        4
    } else {
        8
    };
    let count = desired.min(max_samples.clamp(1, 8));

    let mut out = Vec::with_capacity(count);
    let steps = (count - 1).max(1);
    for i in 0..count {
        let frac = (i as f64) / (steps as f64);
        let target_d = total_dist * frac;
        let idx = pts
            .partition_point(|p| p.cum_dist_m < target_d)
            .min(pts.len() - 1);
        let p = &pts[idx];

        // Compute local travel bearing using a ~250 m look-ahead/behind window for stability
        let mut ahead = idx;
        while ahead + 1 < pts.len() && pts[ahead].cum_dist_m - p.cum_dist_m < 250.0 {
            ahead += 1;
        }
        let mut behind = idx;
        while behind > 0 && p.cum_dist_m - pts[behind].cum_dist_m < 250.0 {
            behind -= 1;
        }
        let bearing = if ahead > behind {
            initial_bearing_deg(
                pts[behind].lon,
                pts[behind].lat,
                pts[ahead].lon,
                pts[ahead].lat,
            )
        } else {
            0.0
        };

        let eta = departure_utc_secs + (total_time * (p.cum_dist_m / total_dist)).round() as i64;
        out.push(WeatherSampleSpec {
            lat: p.lat,
            lon: p.lon,
            dist_m: p.cum_dist_m,
            eta_utc_secs: eta,
            travel_bearing_deg: bearing,
        });
    }
    out
}

const FORECAST_RANGE_ERROR: &str =
    "The entire ride must fit within the available 7-day forecast. Choose another departure.";

/// Builds the batched Open-Meteo Forecast URL for multiple coordinates in a single HTTP request.
pub fn build_open_meteo_url(samples: &[WeatherSampleSpec]) -> Option<String> {
    if samples.is_empty() {
        return None;
    }
    let lats: Vec<String> = samples.iter().map(|s| format!("{:.4}", s.lat)).collect();
    let lons: Vec<String> = samples.iter().map(|s| format!("{:.4}", s.lon)).collect();
    Some(format!(
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&hourly=temperature_2m,precipitation_probability,weather_code,wind_speed_10m,wind_direction_10m&forecast_days=7&timeformat=unixtime&timezone=UTC",
        lats.join(","),
        lons.join(","),
    ))
}

#[derive(Deserialize)]
struct OpenMeteoHourly {
    time: Option<Vec<Option<i64>>>,
    temperature_2m: Option<Vec<Option<f64>>>,
    precipitation_probability: Option<Vec<Option<f64>>>,
    weather_code: Option<Vec<Option<f64>>>,
    wind_speed_10m: Option<Vec<Option<f64>>>,
    wind_direction_10m: Option<Vec<Option<f64>>>,
}

#[derive(Deserialize)]
struct OpenMeteoLocation {
    reason: Option<String>,
    hourly: Option<OpenMeteoHourly>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OpenMeteoResponse {
    Many(Vec<OpenMeteoLocation>),
    One(Box<OpenMeteoLocation>),
}

/// Parses Open-Meteo's single-object or multi-location array JSON response into a [`RouteWeatherReport`].
pub fn parse_open_meteo_response(
    raw: &str,
    samples: &[WeatherSampleSpec],
) -> Result<RouteWeatherReport, String> {
    if samples.is_empty() {
        return Err("no weather samples requested".to_owned());
    }
    let parsed: OpenMeteoResponse =
        serde_json::from_str(raw).map_err(|e| format!("Open-Meteo JSON parse error: {e}"))?;

    // Open-Meteo returns an object for 1 coordinate, or an array of objects for 2+ coordinates
    let items: Vec<OpenMeteoLocation> = match parsed {
        OpenMeteoResponse::Many(v) => v,
        OpenMeteoResponse::One(loc) => vec![*loc],
    };
    if let Some(reason) = items.iter().find_map(|loc| loc.reason.as_deref()) {
        return Err(format!("Open-Meteo error: {reason}"));
    }

    const INCOMPLETE: &str = "Incomplete forecast for this ride. Try again later.";
    if items.len() != samples.len() {
        return Err(INCOMPLETE.to_owned());
    }
    let mut checkpoints = Vec::with_capacity(samples.len());
    for (spec, loc) in samples.iter().zip(items.iter()) {
        let hourly = loc.hourly.as_ref().ok_or(INCOMPLETE)?;
        let times = hourly.time.as_deref().ok_or(INCOMPLETE)?;
        // An hourly forecast covers the final hour, but never a different day
        // or a gap in the provider's data. Check every ETA, including arrival.
        let eta = spec.eta_utc_secs;
        let (slot, hour) = times
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.map(|t| (i, t)))
            .find(|&(_, t)| t <= eta && eta - t < 3600)
            .ok_or(FORECAST_RANGE_ERROR)?;
        let next = times.get(slot + 1).copied().flatten();
        let best_slot = if eta - hour > 1800 && next == Some(hour + 3600) {
            slot + 1
        } else {
            slot
        };
        let get_f64 = |series: Option<&[Option<f64>]>| {
            series
                .and_then(|a| a.get(best_slot))
                .copied()
                .flatten()
                .ok_or(INCOMPLETE)
        };
        let temp_c = get_f64(hourly.temperature_2m.as_deref())?;
        let precip_prob_pct = get_f64(hourly.precipitation_probability.as_deref())?
            .clamp(0.0, 100.0)
            .round() as u8;
        let wind_speed_kmh = get_f64(hourly.wind_speed_10m.as_deref())?.max(0.0);
        let wind_from_deg = get_f64(hourly.wind_direction_10m.as_deref())?.rem_euclid(360.0);
        let weather_code = get_f64(hourly.weather_code.as_deref())?
            .clamp(0.0, 999.0)
            .round() as u16;
        let wind_effect = compute_wind_effect(spec.travel_bearing_deg, wind_from_deg, wind_speed_kmh);

        checkpoints.push(WeatherCheckpoint {
            lat: spec.lat,
            lon: spec.lon,
            dist_m: spec.dist_m,
            eta_utc_secs: spec.eta_utc_secs,
            temp_c,
            precip_prob_pct,
            wind_speed_kmh,
            wind_from_deg,
            weather_code,
            wind_effect,
        });
    }

    let min_temp_c = checkpoints
        .iter()
        .map(|c| c.temp_c)
        .fold(f64::INFINITY, f64::min);
    let max_temp_c = checkpoints
        .iter()
        .map(|c| c.temp_c)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_precip_prob_pct = checkpoints
        .iter()
        .map(|c| c.precip_prob_pct)
        .max()
        .unwrap_or(0);
    let n = checkpoints.len() as f64;
    let avg_tailwind_kmh = checkpoints
        .iter()
        .map(|c| c.wind_effect.tailwind_kmh)
        .sum::<f64>()
        / n;
    let avg_wind_speed_kmh = checkpoints.iter().map(|c| c.wind_speed_kmh).sum::<f64>() / n;

    Ok(RouteWeatherReport {
        checkpoints,
        min_temp_c,
        max_temp_c,
        max_precip_prob_pct,
        avg_tailwind_kmh,
        avg_wind_speed_kmh,
    })
}

const WEATHER_CACHE_MAX_ENTRIES: usize = 8;
const WEATHER_CACHE_TTL_MS: f64 = 10.0 * 60.0 * 1000.0;

struct WeatherCacheEntry {
    url: String,
    utc_day: i64,
    departure_bucket: i64,
    stored_at_ms: f64,
    raw_json: Rc<str>,
}

#[derive(Default)]
struct WeatherCache {
    entries: VecDeque<WeatherCacheEntry>,
}

impl WeatherCache {
    fn lookup(
        &mut self,
        url: &str,
        utc_day: i64,
        departure_bucket: i64,
        now_ms: f64,
    ) -> Option<Rc<str>> {
        self.entries.retain(|e| {
            let age = now_ms - e.stored_at_ms;
            (0.0..=WEATHER_CACHE_TTL_MS).contains(&age)
        });
        self.entries
            .iter()
            .rev()
            .find(|e| {
                e.url == url && e.utc_day == utc_day && e.departure_bucket == departure_bucket
            })
            .map(|e| Rc::clone(&e.raw_json))
    }

    fn insert(
        &mut self,
        url: String,
        utc_day: i64,
        departure_bucket: i64,
        now_ms: f64,
        raw_json: Rc<str>,
    ) {
        self.entries.retain(|e| {
            !(e.url == url && e.utc_day == utc_day && e.departure_bucket == departure_bucket)
        });
        if self.entries.len() >= WEATHER_CACHE_MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(WeatherCacheEntry {
            url,
            utc_day,
            departure_bucket,
            stored_at_ms: now_ms,
            raw_json,
        });
    }
}

thread_local! {
    static WEATHER_CACHE: RefCell<WeatherCache> = RefCell::new(WeatherCache::default());
}

/// Fetches a batched route weather & wind report from Open-Meteo for precomputed route samples,
/// reusing a small 10-minute TTL cache keyed by URL and departure bucket.
pub async fn fetch_route_weather(
    samples: &[WeatherSampleSpec],
) -> Result<RouteWeatherReport, String> {
    // The request specifies UTC and forecast_days=7. Avoid sending coordinates
    // for a ride we already know is outside that window.
    let now_ms = js_sys::Date::now();
    let now = (now_ms / 1000.0) as i64;
    let utc_day = now.div_euclid(86_400);
    let today = utc_day * 86_400;
    let window = today..today + 7 * 86_400;
    if samples.iter().any(|s| !window.contains(&s.eta_utc_secs)) {
        return Err(FORECAST_RANGE_ERROR.to_owned());
    }
    let Some(url) = build_open_meteo_url(samples) else {
        return Err("Plan a route with at least two waypoints first.".to_owned());
    };
    let dep_bucket = samples
        .first()
        .map_or(0, |s| s.eta_utc_secs)
        .div_euclid(600);
    if let Some(cached) =
        WEATHER_CACHE.with(|c| c.borrow_mut().lookup(&url, utc_day, dep_bucket, now_ms))
    {
        return parse_open_meteo_response(&cached, samples);
    }
    let resp = Request::get(&url)
        .send()
        .await
        .map_err(|e| format!("Open-Meteo network error: {e}"))?;
    if !resp.ok() {
        return Err(format!("Open-Meteo HTTP {}", resp.status()));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Open-Meteo read error: {e}"))?;
    let report = parse_open_meteo_response(&text, samples)?;
    let stored_ms = js_sys::Date::now();
    let stored_day = ((stored_ms / 1000.0) as i64).div_euclid(86_400);
    WEATHER_CACHE.with(|c| {
        c.borrow_mut()
            .insert(url, stored_day, dep_bucket, stored_ms, Rc::from(text))
    });
    Ok(report)
}

/// Counts POIs per category for UI chips.
pub fn count_pois_by_category(pois: &[OsmPoi]) -> HashMap<PoiCategory, usize> {
    let mut counts = HashMap::new();
    for p in pois {
        *counts.entry(p.category).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn sample_route() -> ComputedRoute {
        // Straight north route (~11.1 km) near Frankfurt
        let points = vec![
            RoutePoint { lon: 8.68, lat: 50.00, ele: Some(100.0), cum_dist_m: 0.0, grade_pct: 0.0 },
            RoutePoint { lon: 8.68, lat: 50.05, ele: Some(120.0), cum_dist_m: 5560.0, grade_pct: 0.3 },
            RoutePoint { lon: 8.68, lat: 50.10, ele: Some(140.0), cum_dist_m: 11120.0, grade_pct: 0.3 },
        ];
        ComputedRoute {
            distance_m: 11_120,
            filtered_ascend_m: 40,
            total_time_s: 3600,
            bounds: Some((8.68, 50.00, 8.68, 50.10)),
            slope_lat_lon: Vec::new(),
            slope_run_colors: Vec::new(),
            slope_run_counts: Vec::new(),
            points,
            message_rows: Vec::new(),
            highway_breakdown: Vec::new(),
            surface_breakdown: Vec::new(),
            attribute_spans: Vec::new(),
            surface_runs: crate::api::ColorRuns::default(),
            highway_runs: crate::api::ColorRuns::default(),
            climbs: Vec::new(),
        }
    }

    #[test]
    fn pinned_poi_sanitizes_wire_separators() {
        let p = PinnedPoi {
            id: "node/1".into(),
            name: "Café | Alpha, Beta\nStop".into(),
            lon: 8.68,
            lat: 50.11,
            category: PoiCategory::Cafe,
        };
        assert_eq!(p.sanitized_wire_name(), "Café Alpha Beta Stop");
    }

    #[test]
    fn wind_components_follow_meteorological_convention() {
        // Riding North (0°), wind FROM North (0°) at 20 km/h -> pure headwind (-20 km/h tailwind)
        let head = compute_wind_effect(0.0, 0.0, 20.0);
        assert_eq!(head.kind, WindKind::Headwind);
        assert!((head.tailwind_kmh + 20.0).abs() < 1e-6);
        assert!(head.crosswind_kmh.abs() < 1e-6);

        // Riding North (0°), wind FROM South (180°) at 18 km/h -> pure tailwind (+18 km/h)
        let tail = compute_wind_effect(0.0, 180.0, 18.0);
        assert_eq!(tail.kind, WindKind::Tailwind);
        assert!((tail.tailwind_kmh - 18.0).abs() < 1e-6);

        // Riding North (0°), wind FROM West (270°) at 15 km/h -> pure crosswind
        let cross = compute_wind_effect(0.0, 270.0, 15.0);
        assert_eq!(cross.kind, WindKind::Crosswind);
        assert!(cross.tailwind_kmh.abs() < 1e-6);
        assert!((cross.crosswind_kmh - 15.0).abs() < 1e-6);

        // Very light wind -> Calm
        let calm = compute_wind_effect(90.0, 0.0, 3.0);
        assert_eq!(calm.kind, WindKind::Calm);
    }

    #[test]
    fn open_meteo_parser_handles_multi_location_array_and_eta_matching() {
        let route = sample_route();
        let dep = 1_750_000_000i64; // arbitrary UTC unix timestamp
        let samples = build_weather_samples(&route, dep, 2);
        assert_eq!(samples.len(), 2);
        assert!(samples[0].travel_bearing_deg < 5.0 || samples[0].travel_bearing_deg > 355.0);

        let raw = format!(
            r#"[
              {{
                "hourly": {{
                  "time": [{t0}, {t1}],
                  "temperature_2m": [16.5, 18.0],
                  "precipitation_probability": [10, 20],
                  "precipitation": [0.0, 0.2],
                  "weather_code": [1, 2],
                  "wind_speed_10m": [14.0, 16.0],
                  "wind_direction_10m": [180.0, 180.0]
                }}
              }},
              {{
                "hourly": {{
                  "time": [{t0}, {t1}],
                  "temperature_2m": [17.0, 20.5],
                  "precipitation_probability": [15, 35],
                  "precipitation": [0.0, 0.6],
                  "weather_code": [2, 61],
                  "wind_speed_10m": [12.0, 18.0],
                  "wind_direction_10m": [180.0, 180.0]
                }}
              }}
            ]"#,
            t0 = dep,
            t1 = dep + 3600
        );

        let report = parse_open_meteo_response(&raw, &samples).unwrap();
        assert_eq!(report.checkpoints.len(), 2);
        assert!((report.checkpoints[0].temp_c - 16.5).abs() < 1e-6);
        assert!((report.checkpoints[1].temp_c - 20.5).abs() < 1e-6);
        assert_eq!(report.max_precip_prob_pct, 35);
        assert_eq!(report.overall_wind_kind(), WindKind::Tailwind);
        assert!(report.avg_tailwind_kmh > 10.0);
    }

    #[test]
    fn forecast_requires_complete_data_for_every_eta() {
        let route = sample_route();
        let dep = 1_750_000_000;
        let samples = build_weather_samples(&route, dep, 2);
        let mut hourly = serde_json::json!({
            "time": [dep], "temperature_2m": [15.0], "precipitation_probability": [30],
            "precipitation": [0.1], "weather_code": [2], "wind_speed_10m": [10.0],
            "wind_direction_10m": [180.0]
        });
        let parse = |hourly: &serde_json::Value| {
            let loc = serde_json::json!({"hourly":hourly});
            let raw = serde_json::json!([loc,loc]).to_string();
            parse_open_meteo_response(&raw, &samples)
        };
        // Departure fits, arrival is just outside the last available hour.
        assert!(parse(&hourly).unwrap_err().contains("7-day"));
        hourly["time"] = serde_json::json!([dep + 3600]);
        assert!(parse(&hourly).unwrap_err().contains("7-day"));
        hourly["time"] = serde_json::json!([dep, dep + 3600]);
        hourly["temperature_2m"] = serde_json::json!([null, 15.0]);
        assert!(parse(&hourly).unwrap_err().contains("Incomplete"));
    }

    #[test]
    fn sunrise_check_uses_start_location_and_local_solar_day() {
        let route = sample_route();
        let start = &route.points[0];
        let mut end = route.points[2].clone();
        end.lon = 40.0; // Sunrise at the destination precedes sunrise at the start.
        let dep = parse_datetime_local_input("2026-12-17T07:00", 60).unwrap();
        let assessment = evaluate_daylight(dep, 3600, start, &end);
        assert!(assessment.starts_before_sunrise);
        assert!(!assessment.finishes_after_sunset);
        end.lon = -122.0;
        let evening = parse_datetime_local_input("2026-12-17T18:00", -480).unwrap();
        let assessment = evaluate_daylight(evening, 3600, &end, &end);
        assert!(!assessment.starts_before_sunrise);
        assert!(assessment.finishes_after_sunset);
    }

    #[test]
    fn solar_calculator_matches_frankfurt_summer_and_winter_solstice() {
        // Frankfurt (50.11°N, 8.68°E) on June 21: sunrise ~03:15 UTC, sunset ~19:38 UTC
        let summer = compute_sun_times_utc(50.11, 8.68, 2026, 6, 21);
        assert!(!summer.polar_day && !summer.polar_night);
        let sr_h = summer.sunrise_min_utc.unwrap() / 60.0;
        let ss_h = summer.sunset_min_utc.unwrap() / 60.0;
        assert!((3.0..=3.6).contains(&sr_h), "unexpected summer sunrise UTC hour: {sr_h}");
        assert!((19.3..=19.9).contains(&ss_h), "unexpected summer sunset UTC hour: {ss_h}");

        // Frankfurt on Dec 21: sunrise ~07:22 UTC, sunset ~15:26 UTC
        let winter = compute_sun_times_utc(50.11, 8.68, 2026, 12, 21);
        let wsr_h = winter.sunrise_min_utc.unwrap() / 60.0;
        let wss_h = winter.sunset_min_utc.unwrap() / 60.0;
        assert!((7.1..=7.6).contains(&wsr_h), "unexpected winter sunrise UTC hour: {wsr_h}");
        assert!((15.2..=15.7).contains(&wss_h), "unexpected winter sunset UTC hour: {wss_h}");

        // Daylight assessment flags finishing after sunset
        let winter_start = parse_datetime_local_input("2026-12-21T14:30", 60).unwrap();
        let route = sample_route();
        let assess = evaluate_daylight(winter_start, 3 * 3600, &route.points[0], &route.points[2]);
        assert!(assess.finishes_after_sunset);
        assert!(assess.sunset_margin_min.unwrap() < 0);
    }

    #[test]
    fn datetime_local_round_trips_with_timezone_offset() {
        let ts = parse_datetime_local_input("2026-07-15T09:30", 120).unwrap();
        assert_eq!(format_datetime_local_input(ts, 120), "2026-07-15T09:30");
        assert_eq!(format_hhmm_local(ts, 120), "09:30");
        assert_eq!(format_hhmm_local(ts, 0), "07:30");
    }

    #[test]
    fn datetime_local_rejects_invalid_calendar_dates() {
        assert!(parse_datetime_local_input("2026-02-31T10:00", 0).is_none());
        assert!(parse_datetime_local_input("2026-02-29T10:00", 0).is_none());
        assert!(parse_datetime_local_input("2024-02-29T10:00", 0).is_some());
        assert!(parse_datetime_local_input("2026-04-31T10:00", 0).is_none());
        assert!(parse_datetime_local_input("2026-00-10T10:00", 0).is_none());
        assert!(parse_datetime_local_input("2026-13-01T10:00", 0).is_none());
        assert!(parse_datetime_local_input("1900-02-29T10:00", 0).is_none());
        assert!(parse_datetime_local_input("2000-02-29T10:00", 0).is_some());
    }

    #[test]
    fn open_meteo_parser_ignores_null_or_missing_precipitation() {
        let route = sample_route();
        let dep = 1_750_000_000i64;
        let samples = build_weather_samples(&route, dep, 2);
        let loc_null = serde_json::json!({
            "hourly": {
                "time": [dep, dep + 3600],
                "temperature_2m": [16.0, 17.0],
                "precipitation_probability": [20, 30],
                "precipitation": [null, null],
                "weather_code": [1, 2],
                "wind_speed_10m": [10.0, 12.0],
                "wind_direction_10m": [180.0, 180.0]
            }
        });
        let loc_missing = serde_json::json!({
            "hourly": {
                "time": [dep, dep + 3600],
                "temperature_2m": [16.5, 18.0],
                "precipitation_probability": [10, 15],
                "weather_code": [0, 1],
                "wind_speed_10m": [8.0, 9.0],
                "wind_direction_10m": [180.0, 180.0]
            }
        });
        let raw = serde_json::json!([loc_null, loc_missing]).to_string();
        let report = parse_open_meteo_response(&raw, &samples).expect("parse without precipitation");
        assert_eq!(report.checkpoints.len(), 2);
        assert_eq!(report.max_precip_prob_pct, 20);
    }

    #[test]
    #[ignore = "micro-benchmark: run with --release -- --ignored --nocapture"]
    fn bench_poi_projection_30k_x_300() {
        use std::hint::black_box;
        use std::time::Instant;

        // 30,000-pt ~500 km route
        let n_pts = 30_000usize;
        let mut points = Vec::with_capacity(n_pts);
        let mut cum = 0.0f64;
        for i in 0..n_pts {
            let frac = i as f64 / (n_pts - 1) as f64;
            let lon = 7.0 + frac * 4.0 + (i as f64 * 0.02).sin() * 0.004;
            let lat = 49.0 + frac * 2.5 + (i as f64 * 0.017).cos() * 0.004;
            if i > 0 {
                let prev: &RoutePoint = &points[i - 1];
                cum += haversine_m(prev.lon, prev.lat, lon, lat);
            }
            points.push(RoutePoint {
                lon,
                lat,
                ele: Some(200.0),
                cum_dist_m: cum,
                grade_pct: 0.0,
            });
        }
        // 300 POIs scattered within ~1.5 km of the route
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut next_f64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 11) as f64) / ((1u64 << 53) as f64)
        };
        let pois: Vec<(f64, f64)> = (0..300)
            .map(|i| {
                let pt = &points[(i * 99) % n_pts];
                let dlon = (next_f64() - 0.5) * 0.02;
                let dlat = (next_f64() - 0.5) * 0.02;
                (pt.lon + dlon, pt.lat + dlat)
            })
            .collect();

        let mut linear_times = Vec::new();
        let mut linear_sum = 0.0f64;
        for _ in 0..5 {
            let t = Instant::now();
            let mut sum = 0.0f64;
            for &(lon, lat) in &pois {
                if let Some(p) = project_onto_route(black_box(&points), lon, lat) {
                    sum += p.off_route_m + p.cum_dist_m * 1e-6;
                }
            }
            linear_sum = black_box(sum);
            linear_times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        linear_times.sort_by(f64::total_cmp);

        let mut indexed_times = Vec::new();
        let mut indexed_sum = 0.0f64;
        for _ in 0..5 {
            let t = Instant::now();
            let index = RouteProjectionIndex::new(black_box(&points));
            let mut sum = 0.0f64;
            for &(lon, lat) in &pois {
                if let Some(p) = index.project(lon, lat) {
                    sum += p.off_route_m + p.cum_dist_m * 1e-6;
                }
            }
            indexed_sum = black_box(sum);
            indexed_times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        indexed_times.sort_by(f64::total_cmp);
        assert_eq!(linear_sum.to_bits(), indexed_sum.to_bits());
        println!(
            "POI_PROJ_BENCH linear_30k_x_300_med_ms={:.2} indexed_30k_x_300_med_ms={:.2} speedup={:.1}x checksum={:.4}",
            linear_times[linear_times.len() / 2],
            indexed_times[indexed_times.len() / 2],
            linear_times[linear_times.len() / 2] / indexed_times[indexed_times.len() / 2],
            indexed_sum,
        );
    }

    #[test]
    fn route_projection_index_matches_linear_bitwise_on_random_ties_and_antimeridian() {
        let mut seed: u64 = 0xdead_beef_cafe_babe;
        let mut next_f64 = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 11) as f64) / ((1u64 << 53) as f64)
        };

        let assert_same = |label: &str, pts: &[RoutePoint], lon: f64, lat: f64| {
            let lin = project_onto_route(pts, lon, lat);
            let idx = RouteProjectionIndex::new(pts).project(lon, lat);
            match (lin, idx) {
                (None, None) => {}
                (Some(a), Some(b)) => {
                    assert_eq!(a.lon.to_bits(), b.lon.to_bits(), "{label}: lon mismatch");
                    assert_eq!(a.lat.to_bits(), b.lat.to_bits(), "{label}: lat mismatch");
                    assert_eq!(
                        a.cum_dist_m.to_bits(),
                        b.cum_dist_m.to_bits(),
                        "{label}: cum_dist_m mismatch"
                    );
                    assert_eq!(
                        a.off_route_m.to_bits(),
                        b.off_route_m.to_bits(),
                        "{label}: off_route_m mismatch"
                    );
                }
                _ => panic!("{label}: Some/None mismatch"),
            }
        };

        let mk_pt = |lon, lat, cum_dist_m| RoutePoint {
            lon,
            lat,
            ele: None,
            cum_dist_m,
            grade_pct: 0.0,
        };

        // Empty, single-point, coincident, and chunk-boundary lengths
        assert_same("empty", &[], 8.0, 50.0);
        assert_same("single", &[mk_pt(8.68, 50.11, 0.0)], 8.69, 50.12);
        assert_same(
            "coincident",
            &[mk_pt(8.68, 50.11, 0.0), mk_pt(8.68, 50.11, 0.0)],
            8.69,
            50.12,
        );

        // Out-and-back doubled track across 200 segments: forces exact ties across distant chunks!
        let mut doubled = Vec::with_capacity(260);
        for i in 0..130 {
            doubled.push(mk_pt(8.0 + i as f64 * 0.01, 50.0 + (i as f64 * 0.1).sin() * 0.02, i as f64 * 100.0));
        }
        for i in (0..130).rev() {
            doubled.push(mk_pt(8.0 + i as f64 * 0.01, 50.0 + (i as f64 * 0.1).sin() * 0.02, (260 - i) as f64 * 100.0));
        }
        let d_index = RouteProjectionIndex::new(&doubled);
        for &idx_pt in &[0, 63, 64, 65, 128, 129] {
            let p = &doubled[idx_pt];
            let a = project_onto_route(&doubled, p.lon, p.lat).unwrap();
            let b = d_index.project(p.lon, p.lat).unwrap();
            assert_eq!(a.cum_dist_m.to_bits(), b.cum_dist_m.to_bits(), "tie at {idx_pt}");
            assert_eq!(a.off_route_m.to_bits(), b.off_route_m.to_bits());
        }

        // Antimeridian crossing track (200 points oscillating across +/-180 deg) + queries near seam & antipode
        let mut dateline = Vec::with_capacity(200);
        for i in 0..200 {
            let raw_lon = 179.5 + i as f64 * 0.008;
            let lon = if raw_lon > 180.0 { raw_lon - 360.0 } else { raw_lon };
            dateline.push(mk_pt(lon, 20.0 + (i as f64 * 0.05).sin() * 0.5, i as f64 * 500.0));
        }
        let dl_index = RouteProjectionIndex::new(&dateline);
        for &(qlon, qlat) in &[
            (179.995, 20.0),
            (-179.995, 20.1),
            (180.0, 20.2),
            (-180.0, 20.2),
            (0.0, 20.0),
            (179.6, 89.95),
        ] {
            let a = project_onto_route(&dateline, qlon, qlat).unwrap();
            let b = dl_index.project(qlon, qlat).unwrap();
            assert_eq!(a.lon.to_bits(), b.lon.to_bits(), "dateline ({qlon},{qlat})");
            assert_eq!(a.lat.to_bits(), b.lat.to_bits(), "dateline ({qlon},{qlat})");
            assert_eq!(a.cum_dist_m.to_bits(), b.cum_dist_m.to_bits());
            assert_eq!(a.off_route_m.to_bits(), b.off_route_m.to_bits());
        }

        // 50 randomized multi-chunk routes x 40 queries (2,000 bitwise checks)
        for trial in 0..50 {
            let n = 130 + (trial * 7) % 300;
            let mut pts = Vec::with_capacity(n);
            let mut lon = if trial % 5 == 0 {
                179.0
            } else {
                -150.0 + next_f64() * 300.0
            };
            let mut lat = if trial % 7 == 0 {
                85.0 + next_f64() * 4.5
            } else {
                -60.0 + next_f64() * 120.0
            };
            let mut cum = 0.0;
            for _ in 0..n {
                lon += (next_f64() - 0.45) * 0.08;
                if lon > 180.0 {
                    lon -= 360.0;
                } else if lon < -180.0 {
                    lon += 360.0;
                }
                lat = (lat + (next_f64() - 0.5) * 0.06).clamp(-89.9, 89.9);
                cum += 50.0 + next_f64() * 200.0;
                pts.push(mk_pt(lon, lat, cum));
            }
            let index = RouteProjectionIndex::new(&pts);
            for q in 0..40 {
                let anchor = &pts[(q * 13) % n];
                let scale = if q % 4 == 0 { 0.005 } else if q % 4 == 1 { 0.2 } else { 5.0 };
                let mut qlon = anchor.lon + (next_f64() - 0.5) * scale;
                if qlon > 180.0 {
                    qlon -= 360.0;
                } else if qlon < -180.0 {
                    qlon += 360.0;
                }
                let qlat = (anchor.lat + (next_f64() - 0.5) * scale).clamp(-89.9, 89.9);
                let a = project_onto_route(&pts, qlon, qlat).unwrap();
                let b = index.project(qlon, qlat).unwrap();
                assert_eq!(a.lon.to_bits(), b.lon.to_bits(), "trial {trial} q {q}");
                assert_eq!(a.lat.to_bits(), b.lat.to_bits(), "trial {trial} q {q}");
                assert_eq!(a.cum_dist_m.to_bits(), b.cum_dist_m.to_bits());
                assert_eq!(a.off_route_m.to_bits(), b.off_route_m.to_bits());
            }
        }
    }

    #[test]
    fn weather_cache_reuses_entries_and_respects_ttl_day_rollover_and_capacity() {
        let mut cache = WeatherCache::default();
        cache.insert("url1".into(), 20_000, 100, 1_000.0, Rc::from("payload1"));
        assert_eq!(
            cache.lookup("url1", 20_000, 100, 2_000.0).as_deref(),
            Some("payload1")
        );
        // Different UTC day or departure bucket misses cache
        assert!(cache.lookup("url1", 20_001, 100, 2_000.0).is_none());
        assert!(cache.lookup("url1", 20_000, 101, 2_000.0).is_none());
        // Clock stepping backwards or TTL expiry invalidates entry
        assert!(cache.lookup("url1", 20_000, 100, 500.0).is_none());
        cache.insert("url1".into(), 20_000, 100, 1_000.0, Rc::from("payload1"));
        assert!(
            cache
                .lookup("url1", 20_000, 100, 1_000.0 + WEATHER_CACHE_TTL_MS + 1.0)
                .is_none()
        );

        for i in 0..=WEATHER_CACHE_MAX_ENTRIES {
            cache.insert(
                format!("u{i}"),
                20_000,
                100,
                10_000.0,
                Rc::from(format!("p{i}")),
            );
        }
        assert!(cache.lookup("u0", 20_000, 100, 10_000.0).is_none());
        assert!(
            cache
                .lookup(&format!("u{WEATHER_CACHE_MAX_ENTRIES}"), 20_000, 100, 10_000.0)
                .is_some()
        );
    }
}

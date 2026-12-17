//! Client-side data enrichment modules for BRouter Web UI:
//! - OpenStreetMap POIs via Overpass API (with mirror fallback & route corridor / viewport queries)
//! - Street-level & scenic photos via Panoramax STAC API and Wikimedia Commons GeoSearch
//! - Route weather & headwind/tailwind analysis via Open-Meteo Forecast API
//! - Pure-Rust offline NOAA solar sunrise/sunset calculator for daylight warnings

use std::collections::{HashMap, HashSet};

use gloo_net::http::Request;
use serde::{Deserialize, Serialize};

use crate::api::{ComputedRoute, RoutePoint};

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

    pub const fn id(self) -> &'static str {
        match self {
            Self::Bike => "bike",
            Self::Water => "water",
            Self::FoodShop => "food_shop",
            Self::Lodging => "lodging",
            Self::Cafe => "cafe",
            Self::Transport => "transport",
            Self::Shelter => "shelter",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Bike => "Bike & repair",
            Self::Water => "Drinking water",
            Self::FoodShop => "Shops & bakeries",
            Self::Lodging => "Hotels & camp",
            Self::Cafe => "Cafés & food",
            Self::Transport => "Train stations",
            Self::Shelter => "Toilets & shelter",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Bike => "Bike",
            Self::Water => "Water",
            Self::FoodShop => "Shop",
            Self::Lodging => "Stay",
            Self::Cafe => "Café",
            Self::Transport => "Rail",
            Self::Shelter => "Rest",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::Bike => "#2563eb",
            Self::Water => "#0284c7",
            Self::FoodShop => "#16a34a",
            Self::Lodging => "#7c3aed",
            Self::Cafe => "#d97706",
            Self::Transport => "#475569",
            Self::Shelter => "#0d9488",
        }
    }

    pub const fn badge_char(self) -> &'static str {
        match self {
            Self::Bike => "B",
            Self::Water => "W",
            Self::FoodShop => "S",
            Self::Lodging => "H",
            Self::Cafe => "C",
            Self::Transport => "T",
            Self::Shelter => "R",
        }
    }

    /// Returns Overpass QL tag filter clauses for this category.
    fn overpass_clauses(self) -> &'static [&'static str] {
        match self {
            Self::Bike => &[
                r#"["shop"="bicycle"]"#,
                r#"["amenity"="bicycle_repair_station"]"#,
                r#"["amenity"="compressed_air"]"#,
            ],
            Self::Water => &[
                r#"["amenity"="drinking_water"]"#,
                r#"["man_made"="water_tap"]["drinking_water"="yes"]"#,
                r#"["natural"="spring"]["drinking_water"="yes"]"#,
            ],
            Self::FoodShop => &[r#"["shop"~"^(supermarket|convenience|bakery)$"]"#],
            Self::Lodging => {
                &[r#"["tourism"~"^(hotel|guest_house|hostel|motel|camp_site|alpine_hut|wilderness_hut)$"]"#]
            }
            Self::Cafe => &[r#"["amenity"~"^(cafe|restaurant|fast_food|biergarten)$"]"#],
            Self::Transport => &[r#"["railway"~"^(station|halt)$"]"#],
            Self::Shelter => &[r#"["amenity"~"^(toilets|shelter)$"]"#],
        }
    }
}

/// Geographic bounding box (`south <= north`, `west <= east`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MapBounds {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
    pub zoom: u8,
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

    pub fn center(&self) -> (f64, f64) {
        ((self.west + self.east) * 0.5, (self.south + self.north) * 0.5)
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
    pub wikimedia_commons: Option<String>,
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

/// Photo provenance (street-level Panoramax vs. scenic Wikimedia Commons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotoSource {
    Panoramax,
    Wikimedia,
}

impl PhotoSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Panoramax => "Panoramax",
            Self::Wikimedia => "Wikimedia Commons",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::Panoramax => "#9333ea",
            Self::Wikimedia => "#0284c7",
        }
    }
}

/// Geotagged photo item shown on the map and in the Explore gallery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhotoItem {
    pub id: String,
    pub source: PhotoSource,
    pub title: String,
    pub lat: f64,
    pub lon: f64,
    pub thumb_url: String,
    pub full_url: String,
    pub page_url: String,
    pub attribution: Option<String>,
    pub captured_at: Option<String>,
    pub route_dist_m: Option<f64>,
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
    pub travel_bearing_deg: f64,
    pub temp_c: f64,
    pub precip_prob_pct: u8,
    pub precip_mm: f64,
    pub wind_speed_kmh: f64,
    pub wind_from_deg: f64,
    pub weather_code: u16,
    pub wind_effect: WindEffect,
}

/// Aggregated weather summary for a route departure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteWeatherReport {
    pub departure_utc_secs: i64,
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

pub fn haversine_m(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    let r = 6_371_000.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon * 0.5).sin().powi(2);
    2.0 * r * a.sqrt().atan2((1.0 - a).sqrt())
}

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

/// Samples up to `max_points` evenly spaced `(lat, lon)` points along a route.
pub fn sample_route_coords(points: &[RoutePoint], max_points: usize) -> Vec<(f64, f64)> {
    if points.is_empty() || max_points == 0 {
        return Vec::new();
    }
    if points.len() <= max_points {
        return points.iter().map(|p| (p.lat, p.lon)).collect();
    }
    let total_dist = points.last().map_or(0.0, |p| p.cum_dist_m);
    if total_dist <= 1.0 {
        let steps = max_points.saturating_sub(1).max(1);
        return (0..max_points)
            .map(|i| {
                let idx = i * (points.len() - 1) / steps;
                (points[idx].lat, points[idx].lon)
            })
            .collect();
    }
    let mut out = Vec::with_capacity(max_points);
    let steps = max_points.saturating_sub(1).max(1);
    for i in 0..max_points {
        let target = total_dist * (i as f64) / (steps as f64);
        let idx = points.partition_point(|p| p.cum_dist_m < target);
        let p = &points[idx.min(points.len() - 1)];
        out.push((p.lat, p.lon));
    }
    out
}

/// Finds nearest route point's `(cum_dist_m, off_route_m)` for a POI/photo coordinate.
pub fn project_onto_route(points: &[RoutePoint], lon: f64, lat: f64) -> Option<(f64, f64)> {
    if points.is_empty() {
        return None;
    }
    // Stride large routes to keep projection <1ms for hundreds of POIs
    let step = (points.len() / 600).max(1);
    let mut best_idx = 0usize;
    let mut best_d = f64::INFINITY;
    for (idx, p) in points.iter().enumerate().step_by(step) {
        let d = haversine_m(lon, lat, p.lon, p.lat);
        if d < best_d {
            best_d = d;
            best_idx = idx;
        }
    }
    // Refine locally around best coarse match
    let lo = best_idx.saturating_sub(step);
    let hi = (best_idx + step + 1).min(points.len());
    for (idx, p) in points.iter().enumerate().take(hi).skip(lo) {
        let d = haversine_m(lon, lat, p.lon, p.lat);
        if d < best_d {
            best_d = d;
            best_idx = idx;
        }
    }
    Some((points[best_idx].cum_dist_m, best_d))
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
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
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
// Overpass API (OpenStreetMap POIs)
// ---------------------------------------------------------------------------

const OVERPASS_GLOBAL: &str = "https://overpass.private.coffee/api/interpreter";
const OVERPASS_EUROPE: &str = "https://ovp.dresel.systems/api/interpreter";

// The regional mirror only carries the Geofabrik Europe extract. Keep the
// fallback inside its coverage to avoid reporting empty results elsewhere.
pub fn in_europe_mirror_region(lat: f64, lon: f64) -> bool {
    (36.0..=71.0).contains(&lat) && (-11.0..=30.0).contains(&lon)
}

/// Builds an Overpass QL query for selected categories inside a map viewport bounding box.
pub fn build_overpass_bbox_query(categories: &[PoiCategory], bounds: MapBounds) -> Option<String> {
    if categories.is_empty() || !bounds.is_valid() {
        return None;
    }
    let bbox = format!(
        "{:.5},{:.5},{:.5},{:.5}",
        bounds.south, bounds.west, bounds.north, bounds.east
    );
    let mut body = String::from("[out:json][timeout:18];\n(\n");
    for &cat in categories {
        for clause in cat.overpass_clauses() {
            body.push_str(&format!("  nwr{clause}({bbox});\n"));
        }
    }
    body.push_str(");\nout center 250;");
    Some(body)
}

/// Builds an Overpass QL query for selected categories within `radius_m` of a route polyline.
pub fn build_overpass_corridor_query(
    categories: &[PoiCategory],
    route_points: &[RoutePoint],
    radius_m: u32,
) -> Option<String> {
    if categories.is_empty() || route_points.len() < 2 {
        return None;
    }
    // Sample up to 36 vertices so the Overpass `around` filter stays fast even on long routes
    let samples = sample_route_coords(route_points, 36);
    if samples.len() < 2 {
        return None;
    }
    let mut coord_list = String::with_capacity(samples.len() * 20);
    for (i, (lat, lon)) in samples.iter().enumerate() {
        if i > 0 {
            coord_list.push(',');
        }
        coord_list.push_str(&format!("{lat:.5},{lon:.5}"));
    }
    let r = radius_m.clamp(100, 5000);
    let mut body = String::from("[out:json][timeout:20];\n(\n");
    for &cat in categories {
        for clause in cat.overpass_clauses() {
            body.push_str(&format!("  nwr{clause}(around:{r},{coord_list});\n"));
        }
    }
    body.push_str(");\nout center 250;");
    Some(body)
}

fn classify_osm_tags(tags: &serde_json::Map<String, serde_json::Value>, allowed: &[PoiCategory]) -> Option<PoiCategory> {
    let get = |k: &str| tags.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let shop = get("shop");
    let amenity = get("amenity");
    let tourism = get("tourism");
    let railway = get("railway");
    let man_made = get("man_made");
    let natural = get("natural");

    let candidate = if shop == "bicycle"
        || amenity == "bicycle_repair_station"
        || amenity == "compressed_air"
    {
        Some(PoiCategory::Bike)
    } else if (amenity == "drinking_water" && matches!(get("drinking_water"), "" | "yes"))
        || ((man_made == "water_tap" || natural == "spring") && get("drinking_water") == "yes")
    {
        Some(PoiCategory::Water)
    } else if matches!(shop, "supermarket" | "convenience" | "bakery") {
        Some(PoiCategory::FoodShop)
    } else if matches!(
        tourism,
        "hotel" | "guest_house" | "hostel" | "motel" | "camp_site" | "alpine_hut" | "wilderness_hut"
    ) {
        Some(PoiCategory::Lodging)
    } else if matches!(amenity, "cafe" | "restaurant" | "fast_food" | "biergarten") {
        Some(PoiCategory::Cafe)
    } else if matches!(railway, "station" | "halt") {
        Some(PoiCategory::Transport)
    } else if matches!(amenity, "toilets" | "shelter") {
        Some(PoiCategory::Shelter)
    } else {
        None
    }?;

    if allowed.is_empty() || allowed.contains(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn extract_poi_detail(tags: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let get = |k: &str| {
        tags.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let mut parts = Vec::new();
    for key in ["shop", "tourism", "amenity", "railway", "man_made"] {
        if let Some(val) = get(key) {
            parts.push(val.replace('_', " "));
            break;
        }
    }
    if get("service:bicycle:pump") == Some("yes") {
        parts.push("pump".to_owned());
    }
    if get("service:bicycle:tools") == Some("yes") || get("service:bicycle:repair") == Some("yes") {
        parts.push("repair".to_owned());
    }
    if get("fee") == Some("no") {
        parts.push("free".to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn sanitize_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed.to_owned())
    } else if !trimmed.is_empty() && !trimmed.contains(char::is_whitespace) && trimmed.contains('.') {
        Some(format!("https://{trimmed}"))
    } else {
        None
    }
}

/// Parses an Overpass JSON response into deduplicated, classified [`OsmPoi`] records.
pub fn parse_overpass_response(
    raw: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RoutePoint]>,
) -> Result<Vec<OsmPoi>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Overpass JSON parse error: {e}"))?;
    // Overpass can return HTTP 200 and a partial or empty result on timeout.
    if val
        .get("remark")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        return Err("Incomplete Overpass response".to_owned());
    }
    let elements = val
        .get("elements")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Overpass response missing elements array".to_owned())?;

    let mut seen = HashSet::new();
    let mut pois = Vec::with_capacity(elements.len());
    for el in elements {
        let Some(el_type) = el.get("type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(el_id) = el.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        let key = format!("{el_type}/{el_id}");
        if !seen.insert(key.clone()) {
            continue;
        }
        let (lat, lon) = match (
            el.get("lat").and_then(|v| v.as_f64()),
            el.get("lon").and_then(|v| v.as_f64()),
        ) {
            (Some(la), Some(lo)) => (la, lo),
            _ => {
                let Some(center) = el.get("center") else {
                    continue;
                };
                match (
                    center.get("lat").and_then(|v| v.as_f64()),
                    center.get("lon").and_then(|v| v.as_f64()),
                ) {
                    (Some(la), Some(lo)) => (la, lo),
                    _ => continue,
                }
            }
        };
        if !lat.is_finite() || !lon.is_finite() {
            continue;
        }
        let Some(tags) = el.get("tags").and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(category) = classify_osm_tags(tags, requested_categories) else {
            continue;
        };

        let get_tag = |k: &str| {
            tags.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        let detail = extract_poi_detail(tags);
        let name = get_tag("name")
            .or_else(|| get_tag("brand"))
            .or_else(|| get_tag("operator"))
            .or_else(|| {
                detail.clone().map(|mut d| {
                    if let Some(first) = d.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    d
                })
            })
            .unwrap_or_else(|| category.label().to_owned());

        let website = get_tag("website")
            .or_else(|| get_tag("contact:website"))
            .and_then(|u| sanitize_http_url(&u));
        let phone = get_tag("phone").or_else(|| get_tag("contact:phone"));
        let opening_hours = get_tag("opening_hours");
        let wikimedia_commons = get_tag("wikimedia_commons");
        let osm_url = format!("https://www.openstreetmap.org/{el_type}/{el_id}");

        let (route_dist_m, off_route_m) = match route_points {
            Some(pts) => match project_onto_route(pts, lon, lat) {
                Some((rd, off)) => (Some(rd), Some(off)),
                None => (None, None),
            },
            None => (None, None),
        };

        pois.push(OsmPoi {
            id: key,
            category,
            name,
            lat,
            lon,
            detail,
            opening_hours,
            website,
            phone,
            wikimedia_commons,
            osm_url,
            route_dist_m,
            off_route_m,
        });
    }

    // Sort along route when corridor mode, otherwise by category then name
    pois.sort_by(|a, b| match (a.route_dist_m, b.route_dist_m) {
        (Some(da), Some(db)) => da
            .partial_cmp(&db)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name)),
        _ => a
            .category
            .id()
            .cmp(b.category.id())
            .then_with(|| a.name.cmp(&b.name)),
    });

    Ok(pois)
}

/// Only a complete, parseable response counts as a successful search.
pub async fn fetch_overpass_pois(
    query: &str,
    requested_categories: &[PoiCategory],
    route_points: Option<&[RoutePoint]>,
    use_europe_mirror: bool,
) -> Result<Vec<OsmPoi>, String> {
    let endpoints = [
        Some(OVERPASS_GLOBAL),
        use_europe_mirror.then_some(OVERPASS_EUROPE),
    ];
    let body = format!("data={}", encode_uri_component(query));
    let mut rate_limited = false;
    for endpoint in endpoints.into_iter().flatten() {
        let signal = web_sys::AbortSignal::timeout_with_u32(22_000);
        let Ok(req) = Request::post(endpoint)
            .abort_signal(Some(&signal))
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .body(body.clone())
        else {
            continue;
        };
        let Ok(resp) = req.send().await else {
            continue;
        };
        rate_limited |= resp.status() == 429;
        if resp.ok()
            && let Ok(text) = resp.text().await
            && let Ok(pois) = parse_overpass_response(&text, requested_categories, route_points)
        {
            return Ok(pois);
        }
    }
    if rate_limited {
        Err("POI searches are temporarily rate limited. Wait a minute and try again.".to_owned())
    } else {
        Err("Couldn’t load OpenStreetMap places. Try a smaller area, fewer categories or retry later.".to_owned())
    }
}

// ---------------------------------------------------------------------------
// Photos: Wikimedia Commons GeoSearch & Panoramax STAC API
// ---------------------------------------------------------------------------

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parses a Wikimedia Commons `action=query&generator=geosearch&prop=imageinfo|coordinates` JSON response.
pub fn parse_wikimedia_geosearch(
    raw: &str,
    route_points: Option<&[RoutePoint]>,
) -> Result<Vec<PhotoItem>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Wikimedia JSON parse error: {e}"))?;
    let Some(pages) = val
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
    else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for page in pages.values() {
        let Some(page_id) = page.get("pageid").and_then(|v| v.as_u64()) else {
            continue;
        };
        let raw_title = page
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Photo");
        let lower = raw_title.to_ascii_lowercase();
        // Skip non-photographic files (SVGs, PDFs, audio, video)
        if !(lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".png")
            || lower.ends_with(".webp"))
        {
            continue;
        }
        let Some(coord) = page
            .get("coordinates")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        else {
            continue;
        };
        let (Some(lat), Some(lon)) = (
            coord.get("lat").and_then(|v| v.as_f64()),
            coord.get("lon").and_then(|v| v.as_f64()),
        ) else {
            continue;
        };
        let Some(info) = page
            .get("imageinfo")
            .and_then(|ii| ii.as_array())
            .and_then(|a| a.first())
        else {
            continue;
        };
        let Some(full_url) = info.get("url").and_then(|v| v.as_str()).map(ToOwned::to_owned) else {
            continue;
        };
        let thumb_url = info
            .get("thumburl")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| full_url.clone());
        let page_url = info
            .get("descriptionurl")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| full_url.clone());

        let meta = info.get("extmetadata");
        let meta_val = |k: &str| {
            meta.and_then(|m| m.get(k))
                .and_then(|o| o.get("value"))
                .and_then(|v| v.as_str())
                .map(strip_html_tags)
                .filter(|s| !s.is_empty())
        };
        let clean_title = raw_title
            .strip_prefix("File:")
            .unwrap_or(raw_title)
            .rsplit_once('.')
            .map_or(raw_title, |(stem, _)| stem)
            .replace('_', " ");
        let attribution = match (meta_val("Artist"), meta_val("LicenseShortName")) {
            (Some(a), Some(l)) => Some(format!("{a} · {l}")),
            (Some(a), None) => Some(a),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        };
        let captured_at = meta_val("DateTimeOriginal").map(|s| s.chars().take(10).collect());
        let route_dist_m = route_points
            .and_then(|pts| project_onto_route(pts, lon, lat))
            .map(|(d, _)| d);

        out.push(PhotoItem {
            id: format!("wm-{page_id}"),
            source: PhotoSource::Wikimedia,
            title: clean_title,
            lat,
            lon,
            thumb_url,
            full_url,
            page_url,
            attribution,
            captured_at,
            route_dist_m,
        });
    }
    Ok(out)
}

/// Parses a Panoramax STAC `/api/search` FeatureCollection response.
pub fn parse_panoramax_search(
    raw: &str,
    route_points: Option<&[RoutePoint]>,
) -> Result<Vec<PhotoItem>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Panoramax JSON parse error: {e}"))?;
    let Some(features) = val.get("features").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for feat in features {
        let Some(id) = feat.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(coords) = feat
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(|c| c.as_array())
        else {
            continue;
        };
        let (Some(lon), Some(lat)) = (
            coords.first().and_then(|v| v.as_f64()),
            coords.get(1).and_then(|v| v.as_f64()),
        ) else {
            continue;
        };
        let assets = feat.get("assets");
        let asset_href = |name: &str| {
            assets
                .and_then(|a| a.get(name))
                .and_then(|o| o.get("href"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        };
        let Some(thumb_url) = asset_href("thumb").or_else(|| asset_href("sd")) else {
            continue;
        };
        let full_url = asset_href("sd")
            .or_else(|| asset_href("hd"))
            .unwrap_or_else(|| thumb_url.clone());

        let props = feat.get("properties");
        let captured_at = props
            .and_then(|p| p.get("datetime"))
            .and_then(|v| v.as_str())
            .map(|s| s.chars().take(10).collect::<String>());
        let producer = props
            .and_then(|p| p.get("geovisio:producer"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| {
                feat.get("providers")
                    .and_then(|p| p.as_array())
                    .and_then(|a| a.first())
                    .and_then(|o| o.get("name"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
            });
        let title = match &captured_at {
            Some(dt) => format!("Street view ({dt})"),
            None => "Street-level photo".to_owned(),
        };
        let page_url = format!("https://api.panoramax.xyz/#focus=pic&pic={id}");
        let route_dist_m = route_points
            .and_then(|pts| project_onto_route(pts, lon, lat))
            .map(|(d, _)| d);

        out.push(PhotoItem {
            id: format!("px-{id}"),
            source: PhotoSource::Panoramax,
            title,
            lat,
            lon,
            thumb_url,
            full_url,
            page_url,
            attribution: producer,
            captured_at,
            route_dist_m,
        });
    }
    Ok(out)
}

/// Fetches scenic geotagged Wikimedia Commons photos near a list of `(lat, lon)` anchor points.
pub async fn fetch_wikimedia_photos(
    anchors: &[(f64, f64)],
    radius_m: u32,
    route_points: Option<&[RoutePoint]>,
) -> Result<Vec<PhotoItem>, String> {
    if anchors.is_empty() {
        return Ok(Vec::new());
    }
    let r = radius_m.clamp(250, 10_000);
    let mut seen = HashSet::new();
    let mut all = Vec::new();
    let mut last_err = None;

    for &(lat, lon) in anchors.iter().take(4) {
        let url = format!(
            "https://commons.wikimedia.org/w/api.php?action=query&format=json&origin=*&generator=geosearch&ggsnamespace=6&ggscoord={lat:.5}%7C{lon:.5}&ggsradius={r}&ggslimit=12&prop=imageinfo%7Ccoordinates&iiprop=url%7Cextmetadata&iiurlwidth=480"
        );
        match Request::get(&url).send().await {
            Ok(resp) if resp.ok() => {
                if let Ok(text) = resp.text().await
                    && let Ok(items) = parse_wikimedia_geosearch(&text, route_points)
                {
                    for item in items {
                        if seen.insert(item.id.clone()) {
                            all.push(item);
                        }
                    }
                }
            }
            Ok(resp) => {
                last_err = Some(format!("Wikimedia HTTP {}", resp.status()));
            }
            Err(e) => {
                last_err = Some(format!("Wikimedia network error: {e}"));
            }
        }
    }

    if all.is_empty()
        && let Some(err) = last_err
    {
        return Err(err);
    }

    all.sort_by(|a, b| match (a.route_dist_m, b.route_dist_m) {
        (Some(da), Some(db)) => da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal),
        _ => a.title.cmp(&b.title),
    });
    all.truncate(24);
    Ok(all)
}

/// Fetches Panoramax street-level imagery near anchor coordinates (or inside a small search radius).
pub async fn fetch_panoramax_photos(
    anchors: &[(f64, f64)],
    half_deg: f64,
    limit_per_anchor: usize,
    route_points: Option<&[RoutePoint]>,
) -> Result<Vec<PhotoItem>, String> {
    if anchors.is_empty() {
        return Ok(Vec::new());
    }
    let delta = half_deg.clamp(0.0008, 0.04);
    let lim = limit_per_anchor.clamp(1, 20);
    let mut seen = HashSet::new();
    let mut all = Vec::new();
    let mut last_err = None;

    for &(lat, lon) in anchors.iter().take(4) {
        let min_lon = (lon - delta).max(-180.0);
        let max_lon = (lon + delta).min(180.0);
        let min_lat = (lat - delta).max(-89.9);
        let max_lat = (lat + delta).min(89.9);
        let url = format!(
            "https://api.panoramax.xyz/api/search?bbox={min_lon:.5},{min_lat:.5},{max_lon:.5},{max_lat:.5}&limit={lim}"
        );
        match Request::get(&url).send().await {
            Ok(resp) if resp.ok() => {
                if let Ok(text) = resp.text().await
                    && let Ok(items) = parse_panoramax_search(&text, route_points)
                {
                    // Keep spatially separated photos (at least ~35 m apart) when browsing along a route
                    for item in items {
                        if !seen.insert(item.id.clone()) {
                            continue;
                        }
                        if anchors.len() > 1
                            && all
                                .iter()
                                .any(|p: &PhotoItem| haversine_m(p.lon, p.lat, item.lon, item.lat) < 35.0)
                        {
                            continue;
                        }
                        all.push(item);
                    }
                }
            }
            Ok(resp) => {
                last_err = Some(format!("Panoramax HTTP {}", resp.status()));
            }
            Err(e) => {
                last_err = Some(format!("Panoramax network error: {e}"));
            }
        }
    }

    if all.is_empty()
        && let Some(err) = last_err
    {
        return Err(err);
    }

    all.sort_by(|a, b| match (a.route_dist_m, b.route_dist_m) {
        (Some(da), Some(db)) => da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal),
        _ => a.id.cmp(&b.id),
    });
    all.truncate(20);
    Ok(all)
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
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&hourly=temperature_2m,precipitation_probability,precipitation,weather_code,wind_speed_10m,wind_direction_10m&forecast_days=7&timeformat=unixtime&timezone=UTC",
        lats.join(","),
        lons.join(","),
    ))
}

/// Parses Open-Meteo's single-object or multi-location array JSON response into a [`RouteWeatherReport`].
pub fn parse_open_meteo_response(
    raw: &str,
    samples: &[WeatherSampleSpec],
    departure_utc_secs: i64,
) -> Result<RouteWeatherReport, String> {
    if samples.is_empty() {
        return Err("no weather samples requested".to_owned());
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Open-Meteo JSON parse error: {e}"))?;
    if let Some(reason) = val.get("reason").and_then(|v| v.as_str()) {
        return Err(format!("Open-Meteo error: {reason}"));
    }

    // Open-Meteo returns an object for 1 coordinate, or an array of objects for 2+ coordinates
    let items: Vec<&serde_json::Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if val.is_object() {
        vec![&val]
    } else {
        return Err("unexpected Open-Meteo response structure".to_owned());
    };

    const INCOMPLETE: &str = "Incomplete forecast for this ride. Try again later.";
    if items.len() != samples.len() {
        return Err(INCOMPLETE.to_owned());
    }
    let mut checkpoints = Vec::with_capacity(samples.len());
    for (spec, loc) in samples.iter().zip(items.iter()) {
        let hourly = loc.get("hourly").ok_or(INCOMPLETE)?;
        let times = hourly.get("time").and_then(|v| v.as_array()).ok_or(INCOMPLETE)?;
        // An hourly forecast covers the final hour, but never a different day
        // or a gap in the provider's data. Check every ETA, including arrival.
        let eta = spec.eta_utc_secs;
        let (slot, hour) = times
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_i64().map(|t| (i, t)))
            .find(|&(_, t)| t <= eta && eta - t < 3600)
            .ok_or(FORECAST_RANGE_ERROR)?;
        let next = times.get(slot + 1).and_then(|v| v.as_i64());
        let best_slot = if eta - hour > 1800 && next == Some(hour + 3600) {
            slot + 1
        } else {
            slot
        };
        let get_f64 = |key: &str| {
            hourly
                .get(key)
                .and_then(|v| v.as_array())
                .and_then(|a| a.get(best_slot))
                .and_then(|v| v.as_f64())
                .ok_or(INCOMPLETE)
        };
        let temp_c = get_f64("temperature_2m")?;
        let precip_prob_pct = get_f64("precipitation_probability")?.clamp(0.0, 100.0).round() as u8;
        let precip_mm = get_f64("precipitation")?.max(0.0);
        let wind_speed_kmh = get_f64("wind_speed_10m")?.max(0.0);
        let wind_from_deg = get_f64("wind_direction_10m")?.rem_euclid(360.0);
        let weather_code = get_f64("weather_code")?.clamp(0.0, 999.0).round() as u16;
        let wind_effect = compute_wind_effect(spec.travel_bearing_deg, wind_from_deg, wind_speed_kmh);

        checkpoints.push(WeatherCheckpoint {
            lat: spec.lat,
            lon: spec.lon,
            dist_m: spec.dist_m,
            eta_utc_secs: spec.eta_utc_secs,
            travel_bearing_deg: spec.travel_bearing_deg,
            temp_c,
            precip_prob_pct,
            precip_mm,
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
        departure_utc_secs,
        checkpoints,
        min_temp_c,
        max_temp_c,
        max_precip_prob_pct,
        avg_tailwind_kmh,
        avg_wind_speed_kmh,
    })
}

/// Fetches a batched route weather & wind report from Open-Meteo.
pub async fn fetch_route_weather(
    route: &ComputedRoute,
    departure_utc_secs: i64,
) -> Result<RouteWeatherReport, String> {
    let samples = build_weather_samples(route, departure_utc_secs, 6);
    // The request specifies UTC and forecast_days=7. Avoid sending coordinates
    // for a ride we already know is outside that window.
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let today = now.div_euclid(86_400) * 86_400;
    let window = today..today + 7 * 86_400;
    if samples.iter().any(|s| !window.contains(&s.eta_utc_secs)) {
        return Err(FORECAST_RANGE_ERROR.to_owned());
    }
    let Some(url) = build_open_meteo_url(&samples) else {
        return Err("Plan a route with at least two waypoints first.".to_owned());
    };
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
    parse_open_meteo_response(&text, &samples, departure_utc_secs)
}

/// Counts POIs per category for UI chips.
pub fn count_pois_by_category(pois: &[OsmPoi]) -> HashMap<PoiCategory, usize> {
    let mut counts = HashMap::new();
    for p in pois {
        *counts.entry(p.category).or_insert(0) += 1;
    }
    counts
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_route() -> ComputedRoute {
        // Straight north route (~11.1 km) near Frankfurt
        let points = vec![
            RoutePoint { lon: 8.68, lat: 50.00, ele: Some(100.0), cum_dist_m: 0.0, grade_pct: 0.0 },
            RoutePoint { lon: 8.68, lat: 50.05, ele: Some(120.0), cum_dist_m: 5560.0, grade_pct: 0.3 },
            RoutePoint { lon: 8.68, lat: 50.10, ele: Some(140.0), cum_dist_m: 11120.0, grade_pct: 0.3 },
        ];
        ComputedRoute {
            distance_m: 11_120,
            filtered_ascend_m: 40,
            plain_ascend_m: 40,
            total_time_s: 3600,
            total_energy_j: 500_000,
            cost: 12_000,
            coords_json: "[]".into(),
            slope_segments_json: "[]".into(),
            points,
            voice_hints: Vec::new(),
            message_headers: Vec::new(),
            message_rows: Vec::new(),
            highway_breakdown: Vec::new(),
            surface_breakdown: Vec::new(),
        }
    }

    #[test]
    fn overpass_query_builders_generate_valid_bbox_and_corridor_ql() {
        let bbox = MapBounds {
            south: 50.0,
            west: 8.6,
            north: 50.1,
            east: 8.8,
            zoom: 13,
        };
        let ql = build_overpass_bbox_query(&[PoiCategory::Bike, PoiCategory::Water], bbox).unwrap();
        assert!(ql.contains(r#"nwr["shop"="bicycle"](50.00000,8.60000,50.10000,8.80000);"#));
        assert!(ql.contains(r#"nwr["amenity"="drinking_water"](50.00000,8.60000,50.10000,8.80000);"#));
        assert!(ql.contains("out center 250;"));

        let route = sample_route();
        let cql = build_overpass_corridor_query(&[PoiCategory::Lodging], &route.points, 500).unwrap();
        assert!(cql.contains("around:500,50.00000,8.68000,50.05000,8.68000,50.10000,8.68000"));
        assert!(build_overpass_bbox_query(&[], bbox).is_none());
    }

    #[test]
    fn parse_overpass_handles_nodes_ways_dedup_and_route_projection() {
        let raw = r#"{
          "elements": [
            {
              "type": "node", "id": 101, "lat": 50.05, "lon": 8.681,
              "tags": {
                "name": "Radhaus Mitte",
                "shop": "bicycle",
                "opening_hours": "Mo-Fr 09:00-18:00",
                "website": "radhaus.example.de",
                "service:bicycle:pump": "yes"
              }
            },
            {
              "type": "node", "id": 101, "lat": 50.05, "lon": 8.681,
              "tags": { "name": "Duplicate", "shop": "bicycle" }
            },
            {
              "type": "way", "id": 202, "center": { "lat": 50.01, "lon": 8.68 },
              "tags": {
                "name": "Rewe City",
                "shop": "supermarket",
                "phone": "+49 69 12345"
              }
            },
            {
              "type": "node", "id": 303, "lat": 50.09, "lon": 8.68,
              "tags": { "amenity": "drinking_water", "fee": "no" }
            }
          ]
        }"#;

        let route = sample_route();
        let pois = parse_overpass_response(
            raw,
            &[PoiCategory::Bike, PoiCategory::FoodShop, PoiCategory::Water],
            Some(&route.points),
        )
        .unwrap();

        assert_eq!(pois.len(), 3);
        // Sorted by route_dist_m: Rewe (50.01) -> Radhaus (50.05) -> Drinking water (50.09)
        assert_eq!(pois[0].name, "Rewe City");
        assert_eq!(pois[0].category, PoiCategory::FoodShop);
        assert_eq!(pois[0].phone.as_deref(), Some("+49 69 12345"));

        assert_eq!(pois[1].name, "Radhaus Mitte");
        assert_eq!(pois[1].category, PoiCategory::Bike);
        assert_eq!(pois[1].website.as_deref(), Some("https://radhaus.example.de"));
        assert!(pois[1].detail.as_deref().unwrap().contains("pump"));
        assert!(pois[1].off_route_m.unwrap() < 150.0);

        assert_eq!(pois[2].category, PoiCategory::Water);
        assert!(pois[2].name.to_ascii_lowercase().contains("drinking water"));
    }

    #[test]
    fn drinking_water_excludes_unknown_conditional_and_contradictory_tags() {
        use serde_json::json;
        for (tags, potable) in [
            (json!({"man_made":"water_tap"}), false),
            (json!({"man_made":"water_tap","drinking_water":"conditional"}), false),
            (json!({"amenity":"drinking_water","drinking_water":"no"}), false),
            (json!({"natural":"spring","drinking_water":"boil"}), false),
            (json!({"man_made":"water_tap","drinking_water":"yes"}), true),
            (json!({"amenity":"drinking_water"}), true),
            (json!({"natural":"spring","drinking_water":"yes"}), true),
        ] {
            let category = classify_osm_tags(tags.as_object().unwrap(), &[PoiCategory::Water]);
            assert_eq!(category.is_some(), potable, "{tags}");
        }
        let query = build_overpass_corridor_query(&[PoiCategory::Water], &sample_route().points, 250).unwrap();
        assert!(query.contains(r#"["man_made"="water_tap"]["drinking_water"="yes"]"#));
    }

    #[test]
    fn overpass_distinguishes_empty_results_from_provider_failures() {
        for raw in [
            "<html>Service unavailable</html>",
            r#"{"remark":"runtime error: timeout","elements":[]}"#,
            r#"{"error":"unavailable"}"#,
        ] {
            assert!(parse_overpass_response(raw, &[], None).is_err());
        }
        assert!(parse_overpass_response(r#"{"elements":[]}"#, &[], None).unwrap().is_empty());
        assert!(in_europe_mirror_region(50.1, 8.6));
        assert!(!in_europe_mirror_region(40.7, -74.0));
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

        let report = parse_open_meteo_response(&raw, &samples, dep).unwrap();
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
            parse_open_meteo_response(&raw, &samples, dep)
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
    fn parse_wikimedia_and_panoramax_responses() {
        let wm_raw = r##"{
          "query": {
            "pages": {
              "123": {
                "pageid": 123,
                "title": "File:Alte_Oper_Frankfurt.jpg",
                "coordinates": [{ "lat": 50.1158, "lon": 8.6719 }],
                "imageinfo": [{
                  "url": "https://upload.wikimedia.org/full.jpg",
                  "thumburl": "https://upload.wikimedia.org/thumb.jpg",
                  "descriptionurl": "https://commons.wikimedia.org/wiki/File:Alte_Oper_Frankfurt.jpg",
                  "extmetadata": {
                    "Artist": { "value": "<a href=\"#\">Jane Doe</a>" },
                    "LicenseShortName": { "value": "CC BY-SA 4.0" },
                    "DateTimeOriginal": { "value": "2024-05-12 14:22:00" }
                  }
                }]
              },
              "124": {
                "pageid": 124,
                "title": "File:Vector_diagram.svg",
                "coordinates": [{ "lat": 50.11, "lon": 8.68 }],
                "imageinfo": [{ "url": "https://upload.wikimedia.org/v.svg" }]
              }
            }
          }
        }"##;
        let wm = parse_wikimedia_geosearch(wm_raw, None).unwrap();
        assert_eq!(wm.len(), 1);
        assert_eq!(wm[0].title, "Alte Oper Frankfurt");
        assert_eq!(wm[0].attribution.as_deref(), Some("Jane Doe · CC BY-SA 4.0"));
        assert_eq!(wm[0].captured_at.as_deref(), Some("2024-05-12"));

        let px_raw = r#"{
          "type": "FeatureCollection",
          "features": [{
            "id": "abc-123",
            "geometry": { "type": "Point", "coordinates": [8.682, 50.110] },
            "properties": {
              "datetime": "2025-07-04T11:30:00Z",
              "geovisio:producer": "OSM Cyclist"
            },
            "assets": {
              "thumb": { "href": "https://panoramax.example/thumb.jpg" },
              "sd": { "href": "https://panoramax.example/sd.jpg" }
            }
          }]
        }"#;
        let px = parse_panoramax_search(px_raw, None).unwrap();
        assert_eq!(px.len(), 1);
        assert_eq!(px[0].source, PhotoSource::Panoramax);
        assert_eq!(px[0].attribution.as_deref(), Some("OSM Cyclist"));
        assert_eq!(px[0].captured_at.as_deref(), Some("2025-07-04"));
        assert!(px[0].page_url.contains("abc-123"));
    }

    #[test]
    fn datetime_local_round_trips_with_timezone_offset() {
        let ts = parse_datetime_local_input("2026-07-15T09:30", 120).unwrap();
        assert_eq!(format_datetime_local_input(ts, 120), "2026-07-15T09:30");
        assert_eq!(format_hhmm_local(ts, 120), "09:30");
        assert_eq!(format_hhmm_local(ts, 0), "07:30");
    }
}

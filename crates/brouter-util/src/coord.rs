#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Geographic coordinate in WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LonLat {
    pub lon: f64,
    pub lat: f64,
}

impl LonLat {
    #[inline]
    pub const fn new(lon: f64, lat: f64) -> Self {
        Self { lon, lat }
    }

    #[inline]
    pub fn to_raw(self) -> RawCoord {
        RawCoord::from_lon_lat(self.lon, self.lat)
    }
}

/// BRouter's integer micro-degree coordinate representation.
///
/// - `ilon = 180_000_000 + round(lon * 1_000_000)` (range `0..=360_000_000`)
/// - `ilat =  90_000_000 + round(lat * 1_000_000)` (range `0..=180_000_000`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct RawCoord {
    pub ilon: i32,
    pub ilat: i32,
}

impl RawCoord {
    pub const LON_OFFSET: i32 = 180_000_000;
    pub const LAT_OFFSET: i32 = 90_000_000;

    #[inline]
    pub const fn new(ilon: i32, ilat: i32) -> Self {
        Self { ilon, ilat }
    }

    /// Converts WGS84 degrees into BRouter's integer coordinate using the exact
    /// upstream operation order `(int)((deg + offset_deg) * 1e6 + 0.5)`.
    #[inline]
    pub fn from_lon_lat(lon: f64, lat: f64) -> Self {
        let ilon = ((lon + 180.0) * 1_000_000.0 + 0.5) as i32;
        let ilat = ((lat + 90.0) * 1_000_000.0 + 0.5) as i32;
        Self { ilon, ilat }
    }

    #[inline]
    pub fn to_lon_lat(self) -> LonLat {
        LonLat {
            lon: (self.ilon - Self::LON_OFFSET) as f64 * 1e-6,
            lat: (self.ilat - Self::LAT_OFFSET) as f64 * 1e-6,
        }
    }

    #[inline]
    pub fn lon_deg(self) -> f64 {
        (self.ilon - Self::LON_OFFSET) as f64 * 1e-6
    }

    #[inline]
    pub fn lat_deg(self) -> f64 {
        (self.ilat - Self::LAT_OFFSET) as f64 * 1e-6
    }

    /// Packs `(ilon, ilat)` into a 64-bit node ID matching upstream `OsmNode.getIdFromPos()`.
    #[inline]
    pub const fn pack_id(self) -> u64 {
        ((self.ilon as u32 as u64) << 32) | (self.ilat as u32 as u64)
    }

    /// Unpacks a 64-bit node ID back to `RawCoord`.
    #[inline]
    pub const fn from_packed_id(id: u64) -> Self {
        Self {
            ilon: (id >> 32) as i32,
            ilat: (id & 0xffff_ffff) as i32,
        }
    }

    /// Formats `ilon` or `ilat` with exact 6-decimal-place precision matching BRouter GPX/GeoJSON output.
    pub fn format_deg(raw: i32, offset: i32) -> String {
        let v = raw - offset;
        let neg = v < 0;
        let abs = v.unsigned_abs();
        let deg = abs / 1_000_000;
        let frac = abs % 1_000_000;
        if neg {
            format!("-{deg}.{frac:06}")
        } else {
            format!("{deg}.{frac:06}")
        }
    }

    pub fn format_lon(self) -> String {
        Self::format_deg(self.ilon, Self::LON_OFFSET)
    }

    pub fn format_lat(self) -> String {
        Self::format_deg(self.ilat, Self::LAT_OFFSET)
    }

    /// Distance in meters using BRouter's `CheapRuler`.
    #[inline]
    pub fn distance_to(self, other: Self) -> f64 {
        crate::geo::distance(self.ilon, self.ilat, other.ilon, other.ilat)
    }
}

/// BRouter's fixed-point 0.25m elevation encoding (`i16::MIN` means unknown/missing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Elevation(pub i16);

impl Elevation {
    pub const MISSING: Self = Self(i16::MIN);

    #[inline]
    pub const fn from_raw(selev: i16) -> Self {
        Self(selev)
    }

    /// Converts meters to 0.25m fixed-point elevation matching Java's truncation toward zero.
    #[inline]
    pub fn from_meters(meters: f64) -> Self {
        if !meters.is_finite() {
            return Self::MISSING;
        }
        let raw = (meters * 4.0) as i32;
        if raw <= i32::from(i16::MIN) {
            Self(i16::MIN + 1)
        } else if raw > i32::from(i16::MAX) {
            Self(i16::MAX)
        } else {
            Self(raw as i16)
        }
    }

    #[inline]
    pub const fn raw(self) -> i16 {
        self.0
    }

    #[inline]
    pub const fn is_missing(self) -> bool {
        self.0 == i16::MIN
    }

    #[inline]
    pub fn meters(self) -> Option<f64> {
        if self.is_missing() {
            None
        } else {
            Some(f64::from(self.0) / 4.0)
        }
    }

    #[inline]
    pub fn meters_or_zero(self) -> f64 {
        self.meters().unwrap_or(0.0)
    }
}

impl Default for Elevation {
    fn default() -> Self {
        Self::MISSING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coord_round_trip() {
        let c = RawCoord::from_lon_lat(8.720897, 50.002515);
        assert_eq!(c.ilon, 188_720_897);
        assert_eq!(c.ilat, 140_002_515);
        assert_eq!(c.format_lon(), "8.720897");
        assert_eq!(c.format_lat(), "50.002515");
        assert_eq!(RawCoord::from_packed_id(c.pack_id()), c);
    }

    #[test]
    fn negative_coord_formatting() {
        let c = RawCoord::from_lon_lat(-0.123456, -12.000001);
        assert_eq!(c.format_lon(), "-0.123456");
        assert_eq!(c.format_lat(), "-12.000001");
    }

    #[test]
    fn elevation_encoding() {
        assert!(Elevation::MISSING.is_missing());
        assert_eq!(Elevation::MISSING.meters(), None);
        let e = Elevation::from_meters(123.5);
        assert_eq!(e.raw(), 494);
        assert_eq!(e.meters(), Some(123.5));
    }
}

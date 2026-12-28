use std::fmt;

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
            lon: (i64::from(self.ilon) - i64::from(Self::LON_OFFSET)) as f64 * 1e-6,
            lat: (i64::from(self.ilat) - i64::from(Self::LAT_OFFSET)) as f64 * 1e-6,
        }
    }

    #[inline]
    pub fn lon_deg(self) -> f64 {
        (i64::from(self.ilon) - i64::from(Self::LON_OFFSET)) as f64 * 1e-6
    }

    #[inline]
    pub fn lat_deg(self) -> f64 {
        (i64::from(self.ilat) - i64::from(Self::LAT_OFFSET)) as f64 * 1e-6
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

    /// Writes `ilon` or `ilat` with exact 6-decimal-place precision into `out` without heap allocation.
    #[inline]
    pub fn write_deg<W: fmt::Write + ?Sized>(out: &mut W, raw: i32, offset: i32) -> fmt::Result {
        let v = i64::from(raw) - i64::from(offset);
        let neg = v < 0;
        let abs = v.unsigned_abs();
        let mut deg = abs / 1_000_000;
        let mut frac = (abs % 1_000_000) as u32;

        let mut buf = [0u8; 16];
        let mut pos = buf.len();
        for _ in 0..6 {
            pos -= 1;
            buf[pos] = b'0' + (frac % 10) as u8;
            frac /= 10;
        }
        pos -= 1;
        buf[pos] = b'.';
        loop {
            pos -= 1;
            buf[pos] = b'0' + (deg % 10) as u8;
            deg /= 10;
            if deg == 0 {
                break;
            }
        }
        if neg {
            pos -= 1;
            buf[pos] = b'-';
        }
        let s = std::str::from_utf8(&buf[pos..]).unwrap_or("");
        out.write_str(s)
    }

    /// Writes longitude with exact 6-decimal-place precision into `out` without heap allocation.
    #[inline]
    pub fn write_lon<W: fmt::Write + ?Sized>(self, out: &mut W) -> fmt::Result {
        Self::write_deg(out, self.ilon, Self::LON_OFFSET)
    }

    /// Writes latitude with exact 6-decimal-place precision into `out` without heap allocation.
    #[inline]
    pub fn write_lat<W: fmt::Write + ?Sized>(self, out: &mut W) -> fmt::Result {
        Self::write_deg(out, self.ilat, Self::LAT_OFFSET)
    }

    /// Formats `ilon` or `ilat` with exact 6-decimal-place precision matching BRouter GPX/GeoJSON output.
    pub fn format_deg(raw: i32, offset: i32) -> String {
        let mut s = String::with_capacity(12);
        let _ = Self::write_deg(&mut s, raw, offset);
        s
    }

    pub fn format_lon(self) -> String {
        Self::format_deg(self.ilon, Self::LON_OFFSET)
    }

    pub fn format_lat(self) -> String {
        Self::format_deg(self.ilat, Self::LAT_OFFSET)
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
        assert_eq!(RawCoord::format_deg(RawCoord::LON_OFFSET, RawCoord::LON_OFFSET), "0.000000");
        assert_eq!(RawCoord::format_deg(RawCoord::LON_OFFSET - 1, RawCoord::LON_OFFSET), "-0.000001");
        assert_eq!(RawCoord::format_deg(RawCoord::LON_OFFSET + 1, RawCoord::LON_OFFSET), "0.000001");
    }

    #[test]
    fn extreme_corrupt_coords_do_not_panic() {
        let c = RawCoord::new(i32::MIN, i32::MIN);
        assert!(c.lon_deg().is_finite());
        assert!(c.lat_deg().is_finite());
        let ll = c.to_lon_lat();
        assert_eq!(ll.lon, c.lon_deg());
        assert_eq!(ll.lat, c.lat_deg());
        assert_eq!(c.format_lon(), "-2327.483648");
        assert_eq!(c.format_lat(), "-2237.483648");
        assert_eq!(RawCoord::format_deg(i32::MIN, i32::MAX), "-4294.967295");
        assert_eq!(RawCoord::format_deg(i32::MAX, i32::MIN), "4294.967295");
    }
}

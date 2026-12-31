//! Low-level primitives, binary codecs, checksums, and geodesic helpers for BRouter.

pub mod bit_coder;
pub mod byte_io;
pub mod coord;
pub mod crc32;
pub mod error;
pub mod filter;
pub mod geo;
pub mod xml;

pub use bit_coder::{BitReader, BitWriter};
pub use byte_io::{ByteReader, ByteWriter, MixReader};
pub use coord::{LonLat, RawCoord, is_valid_lon_lat};
pub use crc32::{crc32, crc32_update};
pub use error::{Result, UtilError};
pub use filter::{ByteArrayUnifier, FastBuildHasher};
pub use geo::{
    AngleResult, SegmentGeo, SegmentProjection, calc_angle, calc_cos_angle, destination, difference,
    direction, direction_diff, distance, lon_lat_to_meter_scales, midpoint, normalize_angle,
    whole_meters,
};
pub use xml::{escape_json, escape_xml10, write_escape_json, write_escape_xml10};

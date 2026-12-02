//! Intermediate link geometry decoder matching `btools.mapaccess.GeometryDecoder`.

use brouter_util::{ByteReader, RawCoord};

use crate::error::Result;

/// A single intermediate shape point along an `OsmLink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferNode {
    pub coord: RawCoord,
    pub selev: i16,
}

/// Decodes delta-varint intermediate shape points along a link from `source` to `target`.
///
/// When `reverse_link` is true, deltas are stored from `target` toward `source`, so we
/// decode starting at `target` and reverse the resulting vector so points run from
/// `source` to `target`.
pub fn decode_geometry(
    geometry: &[u8],
    source_coord: RawCoord,
    source_selev: i16,
    target_coord: RawCoord,
    target_selev: i16,
    reverse_link: bool,
    out: &mut Vec<TransferNode>,
) -> Result<()> {
    out.clear();
    if geometry.is_empty() {
        return Ok(());
    }
    let (mut olon, mut olat, mut oselev) = if reverse_link {
        (target_coord.ilon, target_coord.ilat, target_selev)
    } else {
        (source_coord.ilon, source_coord.ilat, source_selev)
    };

    let mut r = ByteReader::new(geometry);
    while r.has_more_data() {
        olon = olon.wrapping_add(r.read_var_i32()?);
        olat = olat.wrapping_add(r.read_var_i32()?);
        oselev = oselev.wrapping_add(r.read_var_i32()? as i16);
        out.push(TransferNode {
            coord: RawCoord::new(olon, olat),
            selev: oselev,
        });
    }

    if reverse_link {
        out.reverse();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_util::ByteWriter;

    #[test]
    fn decode_forward_and_reverse_geometry() {
        let src = RawCoord::new(1000, 2000);
        let dst = RawCoord::new(1300, 2300);

        let mut w = ByteWriter::new();
        w.write_var_i32(100);
        w.write_var_i32(100);
        w.write_var_i32(4);
        w.write_var_i32(100);
        w.write_var_i32(100);
        w.write_var_i32(-2);
        let geom = w.into_vec();

        let mut pts = Vec::new();
        decode_geometry(&geom, src, 100, dst, 102, false, &mut pts).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].coord, RawCoord::new(1100, 2100));
        assert_eq!(pts[0].selev, 104);
        assert_eq!(pts[1].coord, RawCoord::new(1200, 2200));
        assert_eq!(pts[1].selev, 102);

        // Reverse link (target=src, source=dst) yields points in reverse order (1200 -> 1100)
        decode_geometry(&geom, dst, 102, src, 100, true, &mut pts).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].coord, RawCoord::new(1200, 2200));
        assert_eq!(pts[1].coord, RawCoord::new(1100, 2100));
    }
}

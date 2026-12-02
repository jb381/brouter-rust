//! Exact port of `btools.util.Crc32`.
//!
//! Note: BRouter initializes CRC to `0xFFFF_FFFF` and omits the final inversion
//! (`^ 0xFFFF_FFFF`) used in standard IEEE 802.3 CRC-32.

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if (c & 1) != 0 {
                c = 0xedb8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// Updates a running BRouter CRC-32 state with `data` (initialize `crc` to `0xFFFF_FFFF`).
#[inline]
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = (crc >> 8) ^ CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    crc
}

/// Computes BRouter's CRC-32 checksum over `data` (matches `btools.util.Crc32.crc`).
#[inline]
pub fn crc32(data: &[u8]) -> i32 {
    crc32_update(0xffff_ffffu32, data) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_upstream_table_and_behavior() {
        assert_eq!(CRC_TABLE[1], 0x7707_3096);
        assert_eq!(CRC_TABLE[255], 0x2d02_ef8d);
        // Empty slice returns 0xFFFFFFFF (-1i32) because no final XOR is applied.
        assert_eq!(crc32(&[]), -1);
        // Standard "123456789" IEEE CRC32 is 0xCBF43926; without final XOR it's !0xCBF43926 = 0x340BC6D9.
        assert_eq!(crc32(b"123456789") as u32, !0xcbf4_3926);
    }
}

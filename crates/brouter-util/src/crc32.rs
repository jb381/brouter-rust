//! Exact port of `btools.util.Crc32`.
//!
//! Note: BRouter initializes CRC to `0xFFFF_FFFF` and omits the final inversion
//! (`^ 0xFFFF_FFFF`) used in standard IEEE 802.3 CRC-32.

const CRC_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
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
        tables[0][i] = c;
        i += 1;
    }

    let mut k = 1usize;
    while k < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = tables[k - 1][i];
            tables[k][i] = (prev >> 8) ^ tables[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
};

/// Updates a running BRouter CRC-32 state with `data` (initialize `crc` to `0xFFFF_FFFF`).
#[inline]
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let (chunks, remainder) = data.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        let one = (word as u32) ^ crc;
        let two = (word >> 32) as u32;
        crc = CRC_TABLES[7][(one & 0xff) as usize]
            ^ CRC_TABLES[6][((one >> 8) & 0xff) as usize]
            ^ CRC_TABLES[5][((one >> 16) & 0xff) as usize]
            ^ CRC_TABLES[4][(one >> 24) as usize]
            ^ CRC_TABLES[3][(two & 0xff) as usize]
            ^ CRC_TABLES[2][((two >> 8) & 0xff) as usize]
            ^ CRC_TABLES[1][((two >> 16) & 0xff) as usize]
            ^ CRC_TABLES[0][(two >> 24) as usize];
    }
    for &byte in remainder {
        crc = (crc >> 8) ^ CRC_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize];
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

    fn crc32_update_ref(mut crc: u32, data: &[u8]) -> u32 {
        for &byte in data {
            crc = (crc >> 8) ^ CRC_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize];
        }
        crc
    }

    #[test]
    fn matches_upstream_table_and_behavior() {
        assert_eq!(CRC_TABLES[0][1], 0x7707_3096);
        assert_eq!(CRC_TABLES[0][255], 0x2d02_ef8d);
        // Empty slice returns 0xFFFFFFFF (-1i32) because no final XOR is applied.
        assert_eq!(crc32(&[]), -1);
        // Standard "123456789" IEEE CRC32 is 0xCBF43926; without final XOR it's !0xCBF43926 = 0x340BC6D9.
        assert_eq!(crc32(b"123456789") as u32, !0xcbf4_3926);
    }

    #[test]
    fn slicing_by_8_matches_bytewise_across_alignments_and_splits() {
        let buf: Vec<u8> = (0..300usize)
            .map(|i| ((i * 131 + 17) ^ (i >> 2)) as u8)
            .collect();
        for &init in &[0xffff_ffffu32, 0, 0x1234_5678, 0xdead_beef] {
            for offset in 0..8usize {
                for len in 0..=64usize {
                    let slice = &buf[offset..offset + len];
                    assert_eq!(
                        crc32_update(init, slice),
                        crc32_update_ref(init, slice),
                        "init={init:#x} offset={offset} len={len}"
                    );
                }
            }
            let full = crc32_update(init, &buf);
            assert_eq!(full, crc32_update_ref(init, &buf));
            for split in 0..=buf.len() {
                let first = crc32_update(init, &buf[..split]);
                let combined = crc32_update(first, &buf[split..]);
                assert_eq!(combined, full, "split={split}");
            }
        }
    }
}

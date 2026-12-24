//! IEEE 802.3 CRC-32 (reflected polynomial `0xEDB88320`).
//!
//! Matches `mh::registry::Crc32Ieee`, `mh::pso_cache::Crc32Ieee`,
//! `mh::pipeline_lib::detail::Crc32Ieee`, and Python `zlib.crc32(data) & 0xFFFFFFFF`.

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        let mut k = 0;
        while k < 8 {
            if (c & 1) != 0 {
                c = 0xEDB8_8320u32 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = make_crc_table();

/// Incrementally updates a raw (unfinalized) CRC-32 state.
///
/// Start with `state = 0xFFFF_FFFF` and finalize by XOR-ing with `0xFFFF_FFFF`.
#[inline]
pub fn crc32_update(mut state: u32, data: &[u8]) -> u32 {
    for &byte in data {
        let idx = ((state ^ u32::from(byte)) & 0xFF) as usize;
        state = CRC_TABLE[idx] ^ (state >> 8);
    }
    state
}

/// Computes the IEEE CRC-32 of `data`.
///
/// Returns `0` for an empty slice (matching C++ `Crc32Ieee(nullptr, 0) == 0`).
#[inline]
pub fn crc32_ieee(data: &[u8]) -> u32 {
    if data.is_empty() {
        return 0;
    }
    crc32_update(0xFFFF_FFFF, data) ^ 0xFFFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(crc32_ieee(&[]), 0);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b"abc"), 0x3524_41C2);
    }

    #[test]
    fn incremental_matches_oneshot() {
        let mut state = 0xFFFF_FFFFu32;
        state = crc32_update(state, b"1234");
        state = crc32_update(state, b"56789");
        assert_eq!(state ^ 0xFFFF_FFFF, crc32_ieee(b"123456789"));
    }
}

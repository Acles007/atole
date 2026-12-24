//! Lighting-tile coordinates for renders wider than 4096 pixels.
//! Ported from @challi1337's #3916, adapted from fablinoo/kelvaroq (GPL-3.0-or-later).
//!
//! The original eight-bit column wraps at tile 256. At 5120x2160 the last
//! 64 columns of 16-pixel tiles consequently lose sunlight. The native code
//! rules and replacement shaders share a buffer and must agree on its layout.
//!
//! The widened word uses bits 0..=8 for x and 9..=16 for y. Only tiles with
//! flag bit 0 set enter the lists, so readers can restore it unconditionally.
//! Bits 17..=31 retain the remaining flags. The decoded values are unchanged
//! for x < 256, and columns through 511 now round-trip.

/// The title's word: the column in the low 8 bits, the row in the next 8, the
/// flags above.
pub fn old_word(x: u32, y: u32, flags: u32) -> u32 {
    (y << 8) | x | (flags << 16)
}

/// The title's reading of its word.
pub fn old_fields(word: u32) -> (u32, u32, u32) {
    (word & 0xFF, (word >> 8) & 0xFF, word >> 16)
}

/// The widened word the patches write: the column in 9 bits, the row above it,
/// the flags' low bit given up.
pub fn word(x: u32, y: u32, flags: u32) -> u32 {
    x | (y << 9) | ((flags << 16) & 0xFFFE_0000)
}

/// The reading of the widened word: the flags come back with their low bit
/// set, as the title's carry it at every site the patches name.
pub fn fields(word: u32) -> (u32, u32, u32) {
    (word & 0x1FF, (word >> 9) & 0xFF, (word >> 16) | 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_widened_word_decodes_as_the_titles_below_256_and_whole_up_to_511() {
        // Representative flag combinations from kelvaroq, including each
        // high bit individually and the required low bit.
        let flags = [
            0x0001, 0x0003, 0x0005, 0x0009, 0x0011, 0x0021, 0x0041, 0x0081, 0x0101, 0x0201,
            0x0401, 0x0801, 0x1001, 0x2001, 0x4001, 0x8001, 0xFFFF, 0x2005, 0x7FFF, 0xAAAB,
            0x5555, 0x0A41, 0x8E2D, 0x4C07,
        ];
        for y in 0..256 {
            for x in 0..512 {
                for &f in &flags {
                    assert_eq!(fields(word(x, y, f)), (x, y, f), "({x}, {y}, {f:#x})");
                    if x < 256 {
                        assert_eq!(fields(word(x, y, f)), old_fields(old_word(x, y, f)));
                    }
                }
            }
        }
        // The title's own overflow, for the record: column 263 reads back as
        // column 7 on row 5, so the band's edge is a wrapped column.
        assert_eq!(old_fields(old_word(256 + 7, 4, 1)), (7, 5, 1));
    }
}
// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust zlib (RFC 1950) and raw DEFLATE (RFC 1951) inflater.
//!
//! This is a local substitute for the `zlib-rs` inflate API used by the
//! workspace port, with no external dependencies and no unsafe code.
#![forbid(unsafe_code)]

use std::fmt;

const WINDOW_LEN: usize = 32_768;
const MAX_BITS: usize = 15;
const MAX_LITLEN_CODES: usize = 286;
const MAX_DIST_CODES: usize = 30;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Outcome of a decompression step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Progress was made or the stream needs more input/output.
    Ok,
    /// The stream reached its final block (and zlib checksum).
    StreamEnd,
    /// No progress was possible with the supplied buffers.
    BufError,
}

/// Flush mode accepted for API compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateFlush {
    /// Decode as much as possible without forcing a flush.
    NoFlush,
    /// Decode to a block boundary.
    SyncFlush,
    /// Decode to a block boundary and reset the window.
    FullFlush,
    /// Decode everything and finish the stream.
    Finish,
}

/// Error returned by [`Inflate::decompress`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InflateError {
    message: &'static str,
}

impl InflateError {
    fn new(message: &'static str) -> Self {
        Self { message }
    }

    /// Human-readable error description.
    pub const fn as_str(&self) -> &'static str {
        self.message
    }
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for InflateError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    ZlibHeader,
    BlockHeader,
    StoredData(usize),
    Compressed,
    Trailer,
    Done,
    Failed,
}

#[derive(Clone, Default)]
struct Huffman {
    counts: [u16; MAX_BITS + 1],
    first_code: [u16; MAX_BITS + 1],
    first_index: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    max_len: u8,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, InflateError> {
        let mut counts = [0u16; MAX_BITS + 1];
        let mut max_len = 0u8;
        for &len in lengths {
            if usize::from(len) > MAX_BITS {
                return Err(InflateError::new("invalid huffman code length"));
            }
            if len != 0 {
                counts[usize::from(len)] += 1;
                max_len = max_len.max(len);
            }
        }

        let mut first_code = [0u16; MAX_BITS + 1];
        let mut first_index = [0u16; MAX_BITS + 1];
        let mut code = 0u32;
        let mut index = 0u32;
        for len in 1..=MAX_BITS {
            let count = u32::from(counts[len]);
            if code + count > (1u32 << len) {
                return Err(InflateError::new("over-subscribed huffman code"));
            }
            first_code[len] = code as u16;
            first_index[len] = index as u16;
            index += count;
            code = (code + count) << 1;
        }

        let mut symbols = vec![0u16; index as usize];
        let mut next_code = first_code;
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = usize::from(len);
            let offset = usize::from(next_code[l] - first_code[l]);
            let slot = usize::from(first_index[l]) + offset;
            symbols[slot] = sym as u16;
            next_code[l] += 1;
        }

        Ok(Self {
            counts,
            first_code,
            first_index,
            symbols,
            max_len,
        })
    }
}

/// Streaming zlib/DEFLATE decompressor.
pub struct Inflate {
    zlib_header: bool,
    window_bits: u8,
    phase: Phase,
    data: Vec<u8>,
    bit_pos: usize,
    total_out: u64,
    adler_s1: u32,
    adler_s2: u32,
    window: Vec<u8>,
    window_pos: usize,
    litlen: Huffman,
    dist: Huffman,
    final_block: bool,
    pending_len: usize,
    pending_dist: usize,
    last_error: Option<&'static str>,
}

impl Inflate {
    /// Creates an inflater. `zlib_header` selects a zlib wrapper (RFC 1950);
    /// `window_bits` is the maximum LZ77 window size (8..=15).
    pub fn new(zlib_header: bool, window_bits: u8) -> Self {
        let window_bits = window_bits.clamp(8, 15);
        Self {
            zlib_header,
            window_bits,
            phase: if zlib_header {
                Phase::ZlibHeader
            } else {
                Phase::BlockHeader
            },
            data: Vec::new(),
            bit_pos: 0,
            total_out: 0,
            adler_s1: 1,
            adler_s2: 0,
            window: vec![0u8; WINDOW_LEN],
            window_pos: 0,
            litlen: Huffman::default(),
            dist: Huffman::default(),
            final_block: false,
            pending_len: 0,
            pending_dist: 0,
            last_error: None,
        }
    }

    /// Resets the inflater for a new stream with the same window size.
    pub fn reset(&mut self, zlib_header: bool) {
        *self = Self::new(zlib_header, self.window_bits);
    }

    /// Total compressed bytes accepted from the input stream.
    pub fn total_in(&self) -> u64 {
        self.data.len() as u64
    }

    /// Total uncompressed bytes emitted so far.
    pub fn total_out(&self) -> u64 {
        self.total_out
    }

    /// Last error message, if any.
    pub fn error_message(&self) -> Option<&str> {
        self.last_error
    }

    /// Decompresses from `input` into `output`, preserving state across calls.
    pub fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        _flush: InflateFlush,
    ) -> Result<Status, InflateError> {
        if self.phase == Phase::Failed {
            return Err(InflateError::new(
                self.last_error.unwrap_or("inflate failed"),
            ));
        }
        if !input.is_empty() {
            self.data.extend_from_slice(input);
        }

        let mut written = 0usize;
        loop {
            if self.phase == Phase::Done {
                return Ok(Status::StreamEnd);
            }
            match self.phase {
                Phase::ZlibHeader => {
                    let byte_pos = self.bit_pos / 8;
                    if self.data.len() < byte_pos + 2 {
                        return Ok(Status::Ok);
                    }
                    let cmf = self.data[byte_pos];
                    let flg = self.data[byte_pos + 1];
                    if cmf & 0x0f != 8 {
                        return Err(self.fail("invalid zlib compression method"));
                    }
                    if cmf >> 4 > 7 {
                        return Err(self.fail("invalid zlib window size"));
                    }
                    if ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
                        return Err(self.fail("invalid zlib header"));
                    }
                    if flg & 0x20 != 0 {
                        return Err(self.fail("preset dictionary not supported"));
                    }
                    self.bit_pos = (byte_pos + 2) * 8;
                    self.phase = Phase::BlockHeader;
                }
                Phase::BlockHeader => {
                    let block = match self.parse_block_header() {
                        Ok(Some(block)) => block,
                        Ok(None) => return Ok(Status::Ok),
                        Err(err) => return Err(self.fail_with(err)),
                    };
                    match block {
                        BlockKind::Stored(0) => self.finish_block(),
                        BlockKind::Stored(len) => self.phase = Phase::StoredData(len),
                        BlockKind::Compressed => self.phase = Phase::Compressed,
                    }
                }
                Phase::StoredData(remaining) => {
                    if written == output.len() {
                        return Ok(Status::Ok);
                    }
                    let byte_pos = self.bit_pos / 8;
                    let available = self.data.len().saturating_sub(byte_pos);
                    if available == 0 {
                        return Ok(Status::Ok);
                    }
                    let take = remaining.min(available).min(output.len() - written);
                    for i in 0..take {
                        let byte = self.data[byte_pos + i];
                        output[written] = byte;
                        written += 1;
                        self.emit_byte(byte);
                    }
                    self.bit_pos += take * 8;
                    let left = remaining - take;
                    if left == 0 {
                        self.finish_block();
                    } else {
                        self.phase = Phase::StoredData(left);
                    }
                }
                Phase::Compressed => {
                    if written == output.len() {
                        return Ok(Status::Ok);
                    }
                    if self.pending_len > 0 {
                        let take = self.pending_len.min(output.len() - written);
                        for _ in 0..take {
                            let idx = (self.window_pos + WINDOW_LEN - self.pending_dist)
                                & (WINDOW_LEN - 1);
                            let byte = self.window[idx];
                            output[written] = byte;
                            written += 1;
                            self.pending_len -= 1;
                            self.emit_byte(byte);
                        }
                        continue;
                    }

                    let symbol_start = self.bit_pos;
                    let decoded =
                        match decode_symbol(&self.litlen, &self.data, symbol_start) {
                            Some(result) => result,
                            None => return Ok(Status::Ok),
                        };
                    let (sym, used) = match decoded {
                        Ok(value) => value,
                        Err(message) => return Err(self.fail(message)),
                    };
                    let used = usize::from(used);

                    if sym < 256 {
                        self.bit_pos = symbol_start + used;
                        let byte = sym as u8;
                        output[written] = byte;
                        written += 1;
                        self.emit_byte(byte);
                    } else if sym == 256 {
                        self.bit_pos = symbol_start + used;
                        self.finish_block();
                    } else if sym <= 285 {
                        let len_idx = usize::from(sym - 257);
                        let len_extra = LEN_EXTRA[len_idx];
                        let Some(len_extra_val) = peek_bits(
                            &self.data,
                            symbol_start + used,
                            u32::from(len_extra),
                        ) else {
                            return Ok(Status::Ok);
                        };
                        let match_len = usize::from(LEN_BASE[len_idx]) + len_extra_val as usize;

                        let dist_symbol_start = symbol_start + used + usize::from(len_extra);
                        let dist_decoded =
                            match decode_symbol(&self.dist, &self.data, dist_symbol_start) {
                                Some(result) => result,
                                None => return Ok(Status::Ok),
                            };
                        let (dsym, dused) = match dist_decoded {
                            Ok(value) => value,
                            Err(message) => return Err(self.fail(message)),
                        };
                        if usize::from(dsym) >= MAX_DIST_CODES {
                            return Err(self.fail("invalid distance code"));
                        }
                        let dist_idx = usize::from(dsym);
                        let dist_extra = DIST_EXTRA[dist_idx];
                        let dused = usize::from(dused);
                        let Some(dist_extra_val) = peek_bits(
                            &self.data,
                            dist_symbol_start + dused,
                            u32::from(dist_extra),
                        ) else {
                            return Ok(Status::Ok);
                        };
                        let distance = usize::from(DIST_BASE[dist_idx]) + dist_extra_val as usize;
                        if distance == 0
                            || distance > WINDOW_LEN
                            || distance as u64 > self.total_out
                        {
                            return Err(self.fail("invalid distance"));
                        }
                        self.bit_pos = dist_symbol_start + dused + usize::from(dist_extra);
                        self.pending_len = match_len;
                        self.pending_dist = distance;
                    } else {
                        return Err(self.fail("invalid literal/length code"));
                    }
                }
                Phase::Trailer => {
                    let aligned = (self.bit_pos + 7) & !7;
                    if self.data.len() * 8 < aligned + 32 {
                        return Ok(Status::Ok);
                    }
                    let byte_pos = aligned / 8;
                    let expected = u32::from_be_bytes([
                        self.data[byte_pos],
                        self.data[byte_pos + 1],
                        self.data[byte_pos + 2],
                        self.data[byte_pos + 3],
                    ]);
                    let actual = (self.adler_s2 << 16) | self.adler_s1;
                    if expected != actual {
                        return Err(self.fail("incorrect data check"));
                    }
                    self.bit_pos = aligned + 32;
                    self.phase = Phase::Done;
                }
                Phase::Done | Phase::Failed => {}
            }
        }
    }

    fn parse_block_header(&mut self) -> Result<Option<BlockKind>, InflateError> {
        let start_bit = self.bit_pos;
        if self.bits_available() < 3 {
            return Ok(None);
        }
        let header = self.read_bits(3).expect("three bits available");
        let bfinal = header & 1 != 0;
        let btype = (header >> 1) & 3;
        match btype {
            0 => {
                self.bit_pos = (self.bit_pos + 7) & !7;
                if self.bits_available() < 32 {
                    self.bit_pos = start_bit;
                    return Ok(None);
                }
                let len = self.read_bits(16).expect("16 bits available") as u16;
                let nlen = self.read_bits(16).expect("16 bits available") as u16;
                if len != !nlen {
                    return Err(InflateError::new("invalid stored block lengths"));
                }
                self.final_block = bfinal;
                Ok(Some(BlockKind::Stored(usize::from(len))))
            }
            1 => {
                let mut lit_lengths = [0u8; 288];
                lit_lengths[..144].fill(8);
                lit_lengths[144..256].fill(9);
                lit_lengths[256..280].fill(7);
                lit_lengths[280..288].fill(8);
                let dist_lengths = [5u8; 32];
                self.litlen = Huffman::build(&lit_lengths)?;
                self.dist = Huffman::build(&dist_lengths)?;
                self.final_block = bfinal;
                Ok(Some(BlockKind::Compressed))
            }
            2 => {
                if self.parse_dynamic_header()?.is_none() {
                    self.bit_pos = start_bit;
                    return Ok(None);
                }
                self.final_block = bfinal;
                Ok(Some(BlockKind::Compressed))
            }
            _ => Err(InflateError::new("invalid block type")),
        }
    }

    fn parse_dynamic_header(&mut self) -> Result<Option<()>, InflateError> {
        let Some(hlit) = self.read_bits(5) else {
            return Ok(None);
        };
        let Some(hdist) = self.read_bits(5) else {
            return Ok(None);
        };
        let Some(hclen) = self.read_bits(4) else {
            return Ok(None);
        };
        let hlit = hlit as usize + 257;
        let hdist = hdist as usize + 1;
        let hclen = hclen as usize + 4;
        if hlit > MAX_LITLEN_CODES || hdist > MAX_DIST_CODES {
            return Err(InflateError::new("invalid dynamic code counts"));
        }

        let mut code_lengths = [0u8; 19];
        for &idx in CODE_LENGTH_ORDER.iter().take(hclen) {
            let Some(value) = self.read_bits(3) else {
                return Ok(None);
            };
            code_lengths[idx] = value as u8;
        }
        let code_length_tree = Huffman::build(&code_lengths)?;

        let total = hlit + hdist;
        let mut lengths = vec![0u8; total];
        let mut i = 0usize;
        while i < total {
            let decoded = match decode_symbol(&code_length_tree, &self.data, self.bit_pos) {
                Some(result) => result,
                None => return Ok(None),
            };
            let (sym, used) = decoded.map_err(InflateError::new)?;
            let symbol_start = self.bit_pos;
            self.bit_pos += usize::from(used);
            match sym {
                0..=15 => {
                    lengths[i] = sym as u8;
                    i += 1;
                }
                16 => {
                    if i == 0 {
                        return Err(InflateError::new("invalid code length repeat"));
                    }
                    let Some(extra) = self.read_bits(2) else {
                        self.bit_pos = symbol_start;
                        return Ok(None);
                    };
                    let repeat = 3 + extra as usize;
                    if i + repeat > total {
                        return Err(InflateError::new("code length repeat overflow"));
                    }
                    let previous = lengths[i - 1];
                    lengths[i..i + repeat].fill(previous);
                    i += repeat;
                }
                17 => {
                    let Some(extra) = self.read_bits(3) else {
                        self.bit_pos = symbol_start;
                        return Ok(None);
                    };
                    let repeat = 3 + extra as usize;
                    if i + repeat > total {
                        return Err(InflateError::new("code length repeat overflow"));
                    }
                    i += repeat;
                }
                18 => {
                    let Some(extra) = self.read_bits(7) else {
                        self.bit_pos = symbol_start;
                        return Ok(None);
                    };
                    let repeat = 11 + extra as usize;
                    if i + repeat > total {
                        return Err(InflateError::new("code length repeat overflow"));
                    }
                    i += repeat;
                }
                _ => return Err(InflateError::new("invalid code length symbol")),
            }
        }

        let litlen = Huffman::build(&lengths[..hlit])?;
        let dist = Huffman::build(&lengths[hlit..])?;
        self.litlen = litlen;
        self.dist = dist;
        Ok(Some(()))
    }

    fn finish_block(&mut self) {
        self.phase = if self.final_block {
            if self.zlib_header {
                Phase::Trailer
            } else {
                Phase::Done
            }
        } else {
            Phase::BlockHeader
        };
    }

    fn emit_byte(&mut self, byte: u8) {
        self.window[self.window_pos] = byte;
        self.window_pos = (self.window_pos + 1) & (WINDOW_LEN - 1);
        self.adler_s1 = (self.adler_s1 + u32::from(byte)) % 65_521;
        self.adler_s2 = (self.adler_s2 + self.adler_s1) % 65_521;
        self.total_out += 1;
    }

    fn bits_available(&self) -> usize {
        self.data.len() * 8 - self.bit_pos
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        let value = peek_bits(&self.data, self.bit_pos, count)?;
        self.bit_pos += count as usize;
        Some(value)
    }

    fn fail(&mut self, message: &'static str) -> InflateError {
        let err = InflateError::new(message);
        self.last_error = Some(message);
        self.phase = Phase::Failed;
        err
    }

    fn fail_with(&mut self, err: InflateError) -> InflateError {
        self.fail(err.message)
    }
}

enum BlockKind {
    Stored(usize),
    Compressed,
}

fn bit_at(data: &[u8], bit: usize) -> u32 {
    u32::from((data[bit / 8] >> (bit % 8)) & 1)
}

fn peek_bits(data: &[u8], bit_pos: usize, count: u32) -> Option<u32> {
    if count == 0 {
        return Some(0);
    }
    let count = count as usize;
    let end = bit_pos.checked_add(count)?;
    if end > data.len() * 8 {
        return None;
    }
    let mut value = 0u32;
    for i in 0..count {
        value |= bit_at(data, bit_pos + i) << i;
    }
    Some(value)
}

fn decode_symbol(
    tree: &Huffman,
    data: &[u8],
    bit_pos: usize,
) -> Option<Result<(u16, u8), &'static str>> {
    if tree.max_len == 0 {
        return Some(Err("empty huffman tree"));
    }
    let total_bits = data.len() * 8;
    let mut code = 0u32;
    for len in 1..=usize::from(tree.max_len) {
        if bit_pos + len > total_bits {
            return None;
        }
        code = (code << 1) | bit_at(data, bit_pos + len - 1);
        let first = u32::from(tree.first_code[len]);
        let count = u32::from(tree.counts[len]);
        if code >= first && code - first < count {
            let idx = usize::from(tree.first_index[len]) + (code - first) as usize;
            return Some(Ok((tree.symbols[idx], len as u8)));
        }
    }
    Some(Err("invalid huffman code"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO_ZLIB: &[u8] = &[
        0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15,
    ];

    const LONG_TEXT_ZLIB: &[u8] = &[
        0x78, 0xda, 0x0b, 0xc9, 0x48, 0x55, 0x28, 0x2c, 0xcd, 0x4c, 0xce, 0x56, 0x48, 0x2a, 0xca,
        0x2f, 0xcf, 0x53, 0x48, 0xcb, 0xaf, 0x50, 0xc8, 0x2a, 0xcd, 0x2d, 0x28, 0x56, 0xc8, 0x2f,
        0x4b, 0x2d, 0x52, 0x28, 0x01, 0x4a, 0xe7, 0x24, 0x56, 0x55, 0x2a, 0xa4, 0xe4, 0xa7, 0xeb,
        0x29, 0x84, 0x8c, 0x2a, 0x1e, 0x55, 0x3c, 0xaa, 0x78, 0x54, 0xf1, 0xa8, 0xe2, 0x51, 0xc5,
        0xa3, 0x8a, 0x47, 0x15, 0x8f, 0x2a, 0x1e, 0x55, 0x3c, 0xaa, 0x78, 0x54, 0xf1, 0xa8, 0xe2,
        0xe1, 0xa2, 0x98, 0x81, 0x91, 0x89, 0x99, 0x85, 0x95, 0x8d, 0x9d, 0x83, 0x93, 0x8b, 0x9b,
        0x87, 0x97, 0x8f, 0x5f, 0x40, 0x50, 0x48, 0x58, 0x44, 0x54, 0x4c, 0x5c, 0x42, 0x52, 0x4a,
        0x5a, 0x46, 0x56, 0x4e, 0x5e, 0x41, 0x51, 0x49, 0x59, 0x45, 0x55, 0x4d, 0x5d, 0x43, 0x53,
        0x4b, 0x5b, 0x47, 0x57, 0x4f, 0xdf, 0xc0, 0xd0, 0xc8, 0xd8, 0xc4, 0xd4, 0xcc, 0xdc, 0xc2,
        0xd2, 0xca, 0xda, 0xc6, 0xd6, 0xce, 0xde, 0xc1, 0xd1, 0xc9, 0xd9, 0xc5, 0xd5, 0xcd, 0xdd,
        0xc3, 0xd3, 0xcb, 0xdb, 0xc7, 0xd7, 0xcf, 0x3f, 0x20, 0x30, 0x28, 0x38, 0x24, 0x34, 0x2c,
        0x3c, 0x22, 0x32, 0x2a, 0x3a, 0x26, 0x36, 0x2e, 0x3e, 0x21, 0x31, 0x29, 0x39, 0x25, 0x35,
        0x2d, 0x3d, 0x23, 0x33, 0x2b, 0x3b, 0x27, 0x37, 0x2f, 0xbf, 0xa0, 0xb0, 0xa8, 0xb8, 0xa4,
        0xb4, 0xac, 0xbc, 0xa2, 0xb2, 0xaa, 0xba, 0xa6, 0xb6, 0xae, 0xbe, 0xa1, 0xb1, 0xa9, 0xb9,
        0xa5, 0xb5, 0xad, 0xbd, 0xa3, 0xb3, 0xab, 0xbb, 0xa7, 0xb7, 0xaf, 0x7f, 0xc2, 0xc4, 0x49,
        0x93, 0xa7, 0x4c, 0x9d, 0x36, 0x7d, 0xc6, 0xcc, 0x59, 0xb3, 0xe7, 0xcc, 0x9d, 0x37, 0x7f,
        0xc1, 0xc2, 0x45, 0x8b, 0x97, 0x2c, 0x5d, 0xb6, 0x7c, 0xc5, 0xca, 0x55, 0xab, 0xd7, 0xac,
        0x5d, 0xb7, 0x7e, 0xc3, 0xc6, 0x4d, 0x9b, 0xb7, 0x6c, 0xdd, 0xb6, 0x7d, 0xc7, 0xce, 0x5d,
        0xbb, 0xf7, 0xec, 0xdd, 0xb7, 0xff, 0xc0, 0xc1, 0x43, 0x87, 0x8f, 0x1c, 0x3d, 0x76, 0xfc,
        0xc4, 0xc9, 0x53, 0xa7, 0xcf, 0x9c, 0x3d, 0x77, 0xfe, 0xc2, 0xc5, 0x4b, 0x97, 0xaf, 0x5c,
        0xbd, 0x76, 0xfd, 0xc6, 0xcd, 0x5b, 0xb7, 0xef, 0xdc, 0xbd, 0x77, 0xff, 0xc1, 0xc3, 0x47,
        0x8f, 0x9f, 0x3c, 0x7d, 0xf6, 0xfc, 0xc5, 0xcb, 0x57, 0xaf, 0xdf, 0xbc, 0x7d, 0xf7, 0xfe,
        0xc3, 0xc7, 0x4f, 0x9f, 0xbf, 0x7c, 0xfd, 0xf6, 0xfd, 0xc7, 0xcf, 0x5f, 0xbf, 0xff, 0xfc,
        0xfd, 0xf7, 0x1f, 0x00, 0x1c, 0xdc, 0x8b, 0xfc,
    ];

    const STORED_ZLIB: &[u8] = &[
        0x78, 0x01, 0x01, 0x6c, 0x00, 0x93, 0xff, 0x73, 0x74, 0x6f, 0x72, 0x65, 0x64, 0x20, 0x62,
        0x6c, 0x6f, 0x63, 0x6b, 0x20, 0x74, 0x65, 0x73, 0x74, 0x20, 0x70, 0x61, 0x79, 0x6c, 0x6f,
        0x61, 0x64, 0x20, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x73, 0x74,
        0x6f, 0x72, 0x65, 0x64, 0x20, 0x62, 0x6c, 0x6f, 0x63, 0x6b, 0x20, 0x74, 0x65, 0x73, 0x74,
        0x20, 0x70, 0x61, 0x79, 0x6c, 0x6f, 0x61, 0x64, 0x20, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
        0x36, 0x37, 0x38, 0x39, 0x73, 0x74, 0x6f, 0x72, 0x65, 0x64, 0x20, 0x62, 0x6c, 0x6f, 0x63,
        0x6b, 0x20, 0x74, 0x65, 0x73, 0x74, 0x20, 0x70, 0x61, 0x79, 0x6c, 0x6f, 0x61, 0x64, 0x20,
        0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0xda, 0xab, 0x23, 0x7a,
    ];

    fn expected_long_text() -> Vec<u8> {
        let sentence = b"The quick brown fox jumps over the lazy dog. ";
        let mut text = Vec::with_capacity(sentence.len() * 80 + 256);
        for _ in 0..80 {
            text.extend_from_slice(sentence);
        }
        text.extend(0u8..=255);
        text
    }

    fn inflate_in_chunks(input: &[u8], chunk_size: usize) -> Result<Vec<u8>, &'static str> {
        let mut state = Inflate::new(true, 15);
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk_size];
        let mut in_pos = 0usize;
        loop {
            let before_in = in_pos;
            let before_out = state.total_out() as usize;
            let status = state
                .decompress(&input[in_pos..], &mut buf, InflateFlush::NoFlush)
                .map_err(|err| err.as_str())?;
            let next_in = state.total_in() as usize;
            let next_out = state.total_out() as usize;
            if next_in < before_in || next_out < before_out || next_out - before_out > buf.len() {
                return Err("invalid inflate progress");
            }
            in_pos = next_in;
            if in_pos > input.len() {
                return Err("total_in past input");
            }
            let produced = next_out - before_out;
            out.extend_from_slice(&buf[..produced]);
            match status {
                Status::StreamEnd => return Ok(out),
                Status::Ok | Status::BufError => {
                    if next_in == before_in && produced == 0 {
                        return Err("truncated or stuck stream");
                    }
                }
            }
        }
    }

    #[test]
    fn inflates_hello_fixed_block() {
        assert_eq!(inflate_in_chunks(HELLO_ZLIB, 64).unwrap(), b"hello");
        for chunk in [1, 2, 3, 5, 64] {
            assert_eq!(inflate_in_chunks(HELLO_ZLIB, chunk).unwrap(), b"hello");
        }
    }

    #[test]
    fn inflates_long_dynamic_block() {
        let expected = expected_long_text();
        assert_eq!(expected.len(), 3856);
        assert_eq!(inflate_in_chunks(LONG_TEXT_ZLIB, 1024).unwrap(), expected);
        assert_eq!(inflate_in_chunks(LONG_TEXT_ZLIB, 23).unwrap(), expected);
    }

    #[test]
    fn inflates_stored_block() {
        let expected = b"stored block test payload 0123456789".repeat(3);
        assert_eq!(inflate_in_chunks(STORED_ZLIB, 64).unwrap(), expected);
    }

    #[test]
    fn inflates_empty_stream() {
        let empty = [0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
        assert_eq!(inflate_in_chunks(&empty, 16).unwrap(), b"");
    }

    #[test]
    fn inflates_with_incremental_input_chunks() {
        let expected = expected_long_text();
        let mut state = Inflate::new(true, 15);
        let mut out = Vec::new();
        let mut fed = 0usize;
        let mut buf = [0u8; 31];
        loop {
            let before_in = state.total_in() as usize;
            let before_out = state.total_out() as usize;
            if fed < LONG_TEXT_ZLIB.len() {
                let input = &LONG_TEXT_ZLIB[fed..fed + 1];
                let status = state
                    .decompress(input, &mut buf, InflateFlush::NoFlush)
                    .unwrap();
                fed = state.total_in() as usize;
                let produced = state.total_out() as usize - before_out;
                out.extend_from_slice(&buf[..produced]);
                if status == Status::StreamEnd {
                    break;
                }
            } else {
                let status = state
                    .decompress(&[], &mut buf, InflateFlush::NoFlush)
                    .unwrap();
                let produced = state.total_out() as usize - before_out;
                out.extend_from_slice(&buf[..produced]);
                if status == Status::StreamEnd {
                    break;
                }
                assert!(
                    state.total_in() as usize != before_in || produced != 0,
                    "incremental inflate stuck"
                );
            }
            if fed > LONG_TEXT_ZLIB.len() {
                panic!("inflater accepted more input than supplied");
            }
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn inflates_raw_deflate_without_zlib_wrapper() {
        let raw = &HELLO_ZLIB[2..HELLO_ZLIB.len() - 4];
        let mut state = Inflate::new(false, 15);
        let mut out = [0u8; 16];
        let status = state
            .decompress(raw, &mut out, InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(status, Status::StreamEnd);
        assert_eq!(&out[..state.total_out() as usize], b"hello");
    }

    #[test]
    fn reset_reuses_inflater_for_new_stream() {
        let mut state = Inflate::new(true, 15);
        let mut out = [0u8; 16];
        let status = state
            .decompress(HELLO_ZLIB, &mut out, InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(status, Status::StreamEnd);
        assert_eq!(&out[..5], b"hello");
        state.reset(true);
        assert_eq!(state.total_in(), 0);
        assert_eq!(state.total_out(), 0);
        let status = state
            .decompress(HELLO_ZLIB, &mut out, InflateFlush::NoFlush)
            .unwrap();
        assert_eq!(status, Status::StreamEnd);
        assert_eq!(&out[..5], b"hello");
    }

    #[test]
    fn rejects_corrupt_streams() {
        assert!(inflate_in_chunks(&[0x00, 0x00], 16).is_err());
        assert!(inflate_in_chunks(&[0x78, 0x9c, 0x07], 16).is_err());

        let mut bad_adler = HELLO_ZLIB.to_vec();
        let last = bad_adler.len() - 1;
        bad_adler[last] ^= 0x01;
        assert!(inflate_in_chunks(&bad_adler, 16).is_err());

        let truncated = &HELLO_ZLIB[..HELLO_ZLIB.len() - 4];
        assert!(inflate_in_chunks(truncated, 16).is_err());

        let mut state = Inflate::new(true, 15);
        let mut out = [0u8; 8];
        let err = state
            .decompress(&[0x00, 0x00], &mut out, InflateFlush::NoFlush)
            .unwrap_err();
        assert!(!err.as_str().is_empty());
        assert!(!state.error_message().unwrap().is_empty());
    }
}

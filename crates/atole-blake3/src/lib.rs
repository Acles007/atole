// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust BLAKE3 implementation written from the public specification.
//!
//! This is a local substitute for the `blake3` crate so the workspace stays
//! free of external dependencies. It implements the standard hash mode with
//! 32-byte output, streaming updates, and hex conversion.
#![forbid(unsafe_code)]

use std::fmt;

const OUT_LEN: usize = 32;
const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

const CHUNK_START: u8 = 1 << 0;
const CHUNK_END: u8 = 1 << 1;
const PARENT: u8 = 1 << 2;
const ROOT: u8 = 1 << 3;

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const MSG_SCHEDULE: [[usize; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];

/// A 32-byte BLAKE3 digest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hash([u8; OUT_LEN]);

impl Hash {
    /// The digest bytes.
    pub const fn as_bytes(&self) -> &[u8; OUT_LEN] {
        &self.0
    }

    /// Builds a digest from raw bytes.
    pub const fn from_bytes(bytes: [u8; OUT_LEN]) -> Self {
        Self(bytes)
    }

    /// Lower-case hexadecimal encoding of the digest.
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(OUT_LEN * 2);
        for byte in self.0 {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Parses a 64-character hexadecimal digest.
    pub fn from_hex(hex: &str) -> Result<Self, HexError> {
        let bytes = hex.as_bytes();
        if bytes.len() != OUT_LEN * 2 {
            return Err(HexError);
        }
        let mut out = [0u8; OUT_LEN];
        for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = hex_nibble(pair[0]).ok_or(HexError)?;
            let lo = hex_nibble(pair[1]).ok_or(HexError)?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }
}

impl AsRef<[u8]> for Hash {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({})", self.to_hex())
    }
}

/// Error returned when a hexadecimal digest is malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HexError;

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid BLAKE3 hex digest")
    }
}

impl std::error::Error for HexError {}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Hashes `input` in one shot and returns its 32-byte digest.
pub fn hash(input: &[u8]) -> Hash {
    let mut hasher = Hasher::new();
    hasher.update(input);
    hasher.finalize()
}

/// Incremental BLAKE3 hasher.
#[derive(Clone)]
pub struct Hasher {
    chunk_buf: [u8; CHUNK_LEN],
    chunk_len: usize,
    chunk_counter: u64,
    cv_stack: Vec<[u32; 8]>,
}

impl Hasher {
    /// Creates a hasher with no input.
    pub fn new() -> Self {
        Self {
            chunk_buf: [0u8; CHUNK_LEN],
            chunk_len: 0,
            chunk_counter: 0,
            cv_stack: Vec::new(),
        }
    }

    /// Feeds input bytes into the hasher.
    pub fn update(&mut self, input: &[u8]) -> &mut Self {
        let mut input = input;
        while !input.is_empty() {
            if self.chunk_len == CHUNK_LEN {
                let cv = chunk_chaining_value(&self.chunk_buf[..self.chunk_len], self.chunk_counter);
                self.push_chunk_cv(cv, self.chunk_counter + 1);
                self.chunk_counter += 1;
                self.chunk_len = 0;
            }
            let take = (CHUNK_LEN - self.chunk_len).min(input.len());
            self.chunk_buf[self.chunk_len..self.chunk_len + take].copy_from_slice(&input[..take]);
            self.chunk_len += take;
            input = &input[take..];
        }
        self
    }

    /// Computes the 32-byte digest without consuming the hasher state.
    pub fn finalize(&self) -> Hash {
        let chunk_output = chunk_output(&self.chunk_buf[..self.chunk_len], self.chunk_counter);
        let root_bytes = if self.cv_stack.is_empty() {
            chunk_output.root_bytes()
        } else {
            let mut cv = chunk_output.chaining_value();
            let mut stack = self.cv_stack.clone();
            while stack.len() > 1 {
                let left = stack.pop().expect("stack length checked");
                cv = parent_cv(&left, &cv);
            }
            let left = stack.pop().expect("stack non-empty");
            parent_output(&left, &cv).root_bytes()
        };
        let mut out = [0u8; OUT_LEN];
        out[..OUT_LEN].copy_from_slice(&root_bytes[..OUT_LEN]);
        Hash(out)
    }

    fn push_chunk_cv(&mut self, mut new_cv: [u32; 8], mut total_chunks: u64) {
        while total_chunks & 1 == 0 {
            let left = self
                .cv_stack
                .pop()
                .expect("BLAKE3 tree has a matching left subtree");
            new_cv = parent_cv(&left, &new_cv);
            total_chunks >>= 1;
        }
        self.cv_stack.push(new_cv);
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

fn compress(
    cv: &[u32; 8],
    block_words: &[u32; 16],
    counter: u64,
    block_len: usize,
    flags: u8,
) -> [u32; 16] {
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len as u32,
        u32::from(flags),
    ];

    for schedule in &MSG_SCHEDULE {
        round(&mut state, block_words, schedule);
    }

    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
    }
    state
}

fn round(state: &mut [u32; 16], m: &[u32; 16], schedule: &[usize; 16]) {
    let s = |i: usize| m[schedule[i]];

    g(state, 0, 4, 8, 12, s(0), s(1));
    g(state, 1, 5, 9, 13, s(2), s(3));
    g(state, 2, 6, 10, 14, s(4), s(5));
    g(state, 3, 7, 11, 15, s(6), s(7));
    g(state, 0, 5, 10, 15, s(8), s(9));
    g(state, 1, 6, 11, 12, s(10), s(11));
    g(state, 2, 7, 8, 13, s(12), s(13));
    g(state, 3, 4, 9, 14, s(14), s(15));
}

fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn words_from_block(block: &[u8]) -> [u32; 16] {
    let mut padded = [0u8; BLOCK_LEN];
    let take = block.len().min(BLOCK_LEN);
    padded[..take].copy_from_slice(&block[..take]);
    let mut words = [0u32; 16];
    for (word, bytes) in words.iter_mut().zip(padded.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    words
}

struct Output {
    input_cv: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: usize,
    flags: u8,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        let out = compress(
            &self.input_cv,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags,
        );
        [
            out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7],
        ]
    }

    fn root_bytes(&self) -> [u8; OUT_LEN] {
        let out = compress(
            &self.input_cv,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags | ROOT,
        );
        let mut bytes = [0u8; OUT_LEN];
        for (i, word) in out.iter().take(8).enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
}

fn chunk_output(chunk: &[u8], counter: u64) -> Output {
    debug_assert!(chunk.len() <= CHUNK_LEN);
    let mut cv = IV;
    let blocks = chunk.len().div_ceil(BLOCK_LEN).max(1);
    for block_index in 0..blocks - 1 {
        let start = block_index * BLOCK_LEN;
        let block = &chunk[start..start + BLOCK_LEN];
        let flags = if block_index == 0 { CHUNK_START } else { 0 };
        let out = compress(&cv, &words_from_block(block), counter, BLOCK_LEN, flags);
        cv = [
            out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7],
        ];
    }
    let last_start = (blocks - 1) * BLOCK_LEN;
    let last = &chunk[last_start..];
    let mut flags = CHUNK_END;
    if blocks == 1 {
        flags |= CHUNK_START;
    }
    Output {
        input_cv: cv,
        block_words: words_from_block(last),
        counter,
        block_len: last.len(),
        flags,
    }
}

fn chunk_chaining_value(chunk: &[u8], counter: u64) -> [u32; 8] {
    chunk_output(chunk, counter).chaining_value()
}

fn parent_output(left: &[u32; 8], right: &[u32; 8]) -> Output {
    let mut block_words = [0u32; 16];
    block_words[..8].copy_from_slice(left);
    block_words[8..].copy_from_slice(right);
    Output {
        input_cv: IV,
        block_words,
        counter: 0,
        block_len: BLOCK_LEN,
        flags: PARENT,
    }
}

fn parent_cv(left: &[u32; 8], right: &[u32; 8]) -> [u32; 8] {
    parent_output(left, right).chaining_value()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn official_short_vectors() {
        assert_eq!(
            hash(b"").to_hex(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            hash(b"abc").to_hex(),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(
            hash(b"").to_string(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn official_pattern_vectors() {
        let cases: &[(usize, &str)] = &[
            (
                0,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            ),
            (
                1,
                "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213",
            ),
            (
                2,
                "7b7015bb92cf0b318037702a6cdd81dee41224f734684c2c122cd6359cb1ee63",
            ),
            (
                3,
                "e1be4d7a8ab5560aa4199eea339849ba8e293d55ca0a81006726d184519e647f",
            ),
            (
                63,
                "e9bc37a594daad83be9470df7f7b3798297c3d834ce80ba85d6e207627b7db7b",
            ),
            (
                64,
                "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
            ),
            (
                65,
                "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
            ),
            (
                1023,
                "10108970eeda3eb932baac1428c7a2163b0e924c9a9e25b35bba72b28f70bd11",
            ),
            (
                1024,
                "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
            ),
            (
                1025,
                "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
            ),
            (
                2048,
                "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a",
            ),
            (
                4096,
                "015094013f57a5277b59d8475c0501042c0b642e531b0a1c8f58d2163229e969",
            ),
            (
                8192,
                "aae792484c8efe4f19e2ca7d371d8c467ffb10748d8a5a1ae579948f718a2a63",
            ),
        ];
        for &(len, expected) in cases {
            let input = pattern(len);
            assert_eq!(hash(&input).to_hex(), expected, "one-shot len={len}");
            let mut hasher = Hasher::new();
            for chunk in input.chunks(97) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize().to_hex(), expected, "streaming len={len}");
        }
    }

    #[test]
    fn incremental_matches_one_shot_for_edge_lengths() {
        for len in [0, 1, 63, 64, 65, 1023, 1024, 1025, 2048, 4096] {
            let input = pattern(len);
            let one_shot = hash(&input);
            for step in [1, 3, 64, 513, 1024, 4096] {
                let mut hasher = Hasher::new();
                for chunk in input.chunks(step) {
                    hasher.update(chunk);
                }
                assert_eq!(hasher.finalize(), one_shot, "len={len} step={step}");
                assert_eq!(hasher.finalize(), one_shot, "repeated finalize");
            }
        }
    }

    #[test]
    fn hex_round_trip_and_display() {
        let h = hash(b"hello");
        let text = h.to_hex();
        assert_eq!(text.len(), 64);
        assert_eq!(text, h.to_string());
        assert_eq!(Hash::from_hex(&text).unwrap(), h);
        assert_eq!(Hash::from_hex(&text.to_ascii_uppercase()).unwrap(), h);
        assert!(Hash::from_hex("zz").is_err());
        assert_eq!(format!("{h}"), text);
        assert_eq!(format!("{h:?}"), format!("Hash({text})"));
        assert_eq!(hex_of(h.as_bytes()), text);
    }
}

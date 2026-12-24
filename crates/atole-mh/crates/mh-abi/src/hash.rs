//! Deterministic hashes and canonical layout fingerprint (§4.4).
//!
//! Pure Rust, `#![forbid(unsafe_code)]`, zero external dependencies.

pub use crate::registry::LAYOUT_POLICY_NEEDS_LOWER16;
use crate::registry::{MregOutputTopology, LAYOUT_MAGIC, LAYOUT_VERSION};

pub const GOLDEN64: u64 = 0x9E37_79B9_7F4A_7C15;
const MIX_C1: u64 = 0xBF58_476D_1CE4_E5B9;
const MIX_C2: u64 = 0x94D0_49BB_1331_11EB;

const FNV1A64_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const FNV1A64_PRIME: u64 = 0x0000_0100_0000_01B3;

/// SplitMix64 finalizer identical to `mh::registry::Mix64` and `registry_schema.mix64`.
#[inline]
pub const fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(GOLDEN64);
    x = (x ^ (x >> 30)).wrapping_mul(MIX_C1);
    x = (x ^ (x >> 27)).wrapping_mul(MIX_C2);
    x ^ (x >> 31)
}

/// FNV-1a 64-bit hash over arbitrary bytes.
#[inline]
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut h = FNV1A64_OFFSET;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV1A64_PRIME);
    }
    h
}

/// FNV-1a 64-bit hash over two `u64` values serialized in little-endian (16 bytes).
///
/// Mirrors `mh::pso_cache::detail::Fnv1a64Le16`.
#[inline]
pub fn fnv1a64_le16(a: u64, b: u64) -> u64 {
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&a.to_le_bytes());
    buf[8..].copy_from_slice(&b.to_le_bytes());
    fnv1a64(&buf)
}

/// Mixes a UMD driver version with a `D3D12Core.dll` fingerprint.
///
/// Mirrors `mh::pso_cache::detail::MixIdentityWithCore`.
#[inline]
pub const fn mix_identity_with_core(umd_version: u64, core_fnv: u64) -> u64 {
    mix64(umd_version ^ mix64(core_fnv ^ GOLDEN64))
}

/// Fast deterministic 64-bit word-at-a-time hash for hot-path cache indexing.
///
/// Pure safe Rust (`#![forbid(unsafe_code)]`). Processes 8-byte little-endian
/// chunks without cryptographic overhead.
#[inline]
pub fn fast_hash64(data: &[u8]) -> u64 {
    let len = data.len() as u64;
    let mut h = GOLDEN64 ^ len.wrapping_mul(MIX_C1);
    let (chunks, rem) = data.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        h = (h ^ w).wrapping_mul(MIX_C2);
        h ^= h >> 31;
    }
    let mut tail = 0u64;
    for (i, &b) in rem.iter().enumerate() {
        tail |= u64::from(b) << (i * 8);
    }
    mix64(h ^ tail ^ len)
}

/// Deterministically combines stream component fast hashes into a single 64-bit lookup key.
#[inline]
pub const fn compute_stream_fast_hash(
    as_fast: u64,
    ms_fast: u64,
    ps_fast: u64,
    root_sig_hash64: u64,
    gfx_state_fast: u64,
    flags: u32,
) -> u64 {
    let mut h = mix64(ms_fast ^ 0x4D48_4D49_5354_524Du64);
    h = mix64(h ^ as_fast.wrapping_add(GOLDEN64));
    h = mix64(h ^ ps_fast.wrapping_add(MIX_C1));
    h = mix64(h ^ root_sig_hash64.wrapping_add(MIX_C2));
    h = mix64(h ^ gfx_state_fast.wrapping_add(0xD6E8_FEB8_6659_FD93));
    mix64(h ^ (flags as u64))
}

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        sha256_compress(&mut state, block);
    }

    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    if rem.len() >= 56 {
        sha256_compress(&mut state, &tail);
        tail = [0u8; 64];
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &tail);

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Returns `SHA-256(data)[:8]` interpreted as a little-endian `u64`.
///
/// Mirrors `registry_schema.sha256_u64`.
#[inline]
pub fn sha256_u64(data: &[u8]) -> u64 {
    let digest = sha256(data);
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

/// Canonical layout fingerprint inputs (§4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutKey {
    pub layout_version: u16,
    pub convert_abi: u32,
    pub dxil_ms_hash: u64,
    pub dxil_ps_hash: u64,
    pub dxil_as_hash: u64,
    pub root_sig_hash: u64,
    pub numthreads_x: u16,
    pub numthreads_y: u16,
    pub numthreads_z: u16,
    pub shader_max_verts: u16,
    pub shader_max_prims: u16,
    pub output_topology: u16,
    pub policy: u32,
}

impl LayoutKey {
    /// Creates a `LayoutKey` using the current ABI, `LAYOUT_VERSION`, and `TRIANGLE` topology.
    pub const fn new(dxil_ms_hash: u64, dxil_ps_hash: u64, dxil_as_hash: u64, root_sig_hash: u64) -> Self {
        Self {
            layout_version: LAYOUT_VERSION,
            convert_abi: crate::registry::CONVERT_ABI_CURRENT,
            dxil_ms_hash,
            dxil_ps_hash,
            dxil_as_hash,
            root_sig_hash,
            numthreads_x: 128,
            numthreads_y: 1,
            numthreads_z: 1,
            shader_max_verts: 64,
            shader_max_prims: 126,
            output_topology: MregOutputTopology::Triangle as u16,
            policy: 0,
        }
    }

    /// Sets `policy = LAYOUT_POLICY_NEEDS_LOWER16` if `needs_lower16` is true, else `0`.
    pub const fn with_needs_lower16(mut self, needs_lower16: bool) -> Self {
        self.policy = if needs_lower16 {
            LAYOUT_POLICY_NEEDS_LOWER16
        } else {
            0
        };
        self
    }
}

/// Size in bytes of the canonical layout fingerprint (`<4sHI4Q6HHI` = 60 B).
pub const LAYOUT_CANONICAL_LEN: usize = 60;

/// Serializes a `LayoutKey` into the exact 60-byte canonical little-endian buffer
/// matching `registry_schema.layout_canonical_bytes`.
pub fn layout_canonical_bytes(key: &LayoutKey) -> Result<[u8; LAYOUT_CANONICAL_LEN], &'static str> {
    if key.layout_version != LAYOUT_VERSION {
        return Err("unsupported layout_version");
    }
    let mut out = [0u8; LAYOUT_CANONICAL_LEN];
    out[0..4].copy_from_slice(&LAYOUT_MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&key.layout_version.to_le_bytes());
    out[6..10].copy_from_slice(&key.convert_abi.to_le_bytes());
    out[10..18].copy_from_slice(&key.dxil_ms_hash.to_le_bytes());
    out[18..26].copy_from_slice(&key.dxil_ps_hash.to_le_bytes());
    out[26..34].copy_from_slice(&key.dxil_as_hash.to_le_bytes());
    out[34..42].copy_from_slice(&key.root_sig_hash.to_le_bytes());
    out[42..44].copy_from_slice(&key.numthreads_x.to_le_bytes());
    out[44..46].copy_from_slice(&key.numthreads_y.to_le_bytes());
    out[46..48].copy_from_slice(&key.numthreads_z.to_le_bytes());
    out[48..50].copy_from_slice(&key.shader_max_verts.to_le_bytes());
    out[50..52].copy_from_slice(&key.shader_max_prims.to_le_bytes());
    out[52..54].copy_from_slice(&key.output_topology.to_le_bytes());
    out[54..56].copy_from_slice(&0u16.to_le_bytes());
    out[56..60].copy_from_slice(&key.policy.to_le_bytes());
    Ok(out)
}

/// Computes `layout_hash = SHA-256(layout_canonical_bytes(key))[:8]` in LE.
pub fn compute_layout_hash(key: &LayoutKey) -> Result<u64, &'static str> {
    let bytes = layout_canonical_bytes(key)?;
    Ok(sha256_u64(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use core::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    #[test]
    fn mix64_known_vectors() {
        assert_eq!(mix64(0), 0xE220_A839_7B1D_CDAF);
        assert_eq!(mix64(1), 0x910A_2DEC_8902_5CC1);
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_boundary_lengths() {
        // Exercise 55, 56, 63, 64, 65 byte padding boundaries
        for len in [55usize, 56, 63, 64, 65, 119, 120, 128] {
            let buf = vec![0x61u8; len];
            let d = sha256(&buf);
            assert_ne!(d, [0u8; 32]);
        }
    }

    #[test]
    fn layout_hash_matches_python_golden() {
        let key = LayoutKey::new(
            0x1000_0000_0000_0001,
            0x2000_0000_0000_0002,
            0,
            0x3000_0000_0000_0003,
        )
        .with_needs_lower16(true);
        let canon = layout_canonical_bytes(&key).unwrap();
        assert_eq!(
            hex(&canon),
            "4d484c5901000b000000010000000000001002000000000000200000000000000000030000000000003080000100010040007e000300000001000000"
        );
        assert_eq!(compute_layout_hash(&key).unwrap(), 0x0a54_7e5c_e905_f118);
    }
}

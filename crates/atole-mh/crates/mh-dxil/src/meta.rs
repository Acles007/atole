//! ABI 11 metadata constants, `MetaFile`/`VariantMeta` binary serialization,
//! `MsMeta`/`MsInfo`/`AsInfo` extraction, `ShouldPreferDirectR16`, and bundle
//! validation helpers.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/dxil/dxil_converter.{h,cpp}`,
//! `refs/mesh-hybrid-cpp/src/proxy/ms_meta.{h,cpp}`, and `ParseMsInfo` /
//! `ParseAsInfo` / `ShouldPreferDirectR16` in `src/dxil/llvm_ir.cpp`.

use mh_abi::crc32::crc32_update as crc32_ieee_update;

use crate::bitcode::Bitstream;
use crate::dxbc::{parse_psv0, parse_sfi0, sfi0_has_low_precision, DxbcContainer};
use crate::ir::{
    call_post_dominates, entry_fn_name, entry_info_of, has_native16_types, md_items, md_ref,
    parse_int, shader_kind_of, strip_debug_info, BitcodeModule, IrModule,
};
use crate::DxilError;

// ---------------------------------------------------------------------------
// ABI 11 constants (dxil_converter.h)
// ---------------------------------------------------------------------------

pub const K_META_MAGIC: u32 = 0x544D_484D; // "MHMT" LE
pub const K_META_VERSION: u16 = 1;
pub const K_META_HEADER_SIZE: u32 = 208;

pub const K_SCRATCH_CAP: u32 = 48 << 20;
pub const K_DRAW_ARGS_OFFSET: u32 = K_SCRATCH_CAP;
pub const K_INDIRECT_DRAW_ARG_STRIDE: u32 = 20;
pub const K_DRAW_ARGS_REGION_BYTES: u32 = 64 * 1024;
pub const K_INDIRECT_COUNT_RESERVE_BYTES: u32 = 256;
pub const K_MAX_FAST_GROUPS: u32 =
    (K_DRAW_ARGS_REGION_BYTES - K_INDIRECT_COUNT_RESERVE_BYTES) / K_INDIRECT_DRAW_ARG_STRIDE; // 3264
/// Shared 32-byte VS params record written by GPU for `index_only` variants:
/// `[dimx, dimy, dimz, 0, magic_x, magic_y, 0, 0]`. It lives in the free gap
/// between the compacted draw-args array and `K_INDIRECT_COUNT_OFFSET`.
pub const K_EMU_VS_PARAMS_OFFSET: u32 =
    K_DRAW_ARGS_OFFSET + K_MAX_FAST_GROUPS * K_INDIRECT_DRAW_ARG_STRIDE;
pub const K_INDIRECT_COUNT_OFFSET: u32 = K_DRAW_ARGS_OFFSET + K_DRAW_ARGS_REGION_BYTES - 16;
pub const K_TRASH_OFFSET: u32 = K_SCRATCH_CAP + K_DRAW_ARGS_REGION_BYTES;
pub const K_TRASH_REGION_BYTES: u32 = 1 << 20;
pub const K_AS_HEADER_OFFSET: u32 = K_TRASH_OFFSET + K_TRASH_REGION_BYTES; // 0x0311_0000
pub const K_AS_HEADER_BYTES: u32 = 256;
pub const K_AS_DISPATCH_ARGS_OFFSET: u32 = K_AS_HEADER_OFFSET + 16;
pub const K_AS_WORKLIST_OFFSET: u32 = K_AS_HEADER_OFFSET + K_AS_HEADER_BYTES; // 0x0311_0100
pub const K_AS_WORKLIST_ENTRY_BYTES: u32 = 16;
pub const K_AS_WORKLIST_BYTES: u32 = 4 << 20;
pub const K_AS_MAX_WORKLIST_ENTRIES: u32 = K_AS_WORKLIST_BYTES / K_AS_WORKLIST_ENTRY_BYTES; // 262_144
pub const K_AS_PAYLOAD_POOL_OFFSET: u32 = K_AS_WORKLIST_OFFSET + K_AS_WORKLIST_BYTES; // 0x0351_0100
pub const K_AS_PAYLOAD_POOL_BYTES: u32 = 16 << 20;
pub const K_AS_MAX_PAYLOAD_BYTES: u32 = 16_384;
pub const K_SCRATCH_TOTAL: u32 = K_AS_PAYLOAD_POOL_OFFSET + K_AS_PAYLOAD_POOL_BYTES;

pub const VARIANT_FLAG_AVAILABLE: u32 = 1 << 0;
pub const VARIANT_FLAG_INDEX_ONLY: u32 = 1 << 1;
pub const VARIANT_FLAG_NAN_SANITIZED: u32 = 1 << 2;
pub const VARIANT_FLAG_NEEDS_LOWER16: u32 = 1 << 3;
pub const VARIANT_FLAG_AMPLIFICATION: u32 = 1 << 4;
pub const VARIANT_FLAG_REJECTED: u32 = 1 << 5;
pub const VARIANT_FLAG_NAN_FREE_FAST: u32 = 1 << 6;
pub const VARIANT_FLAG_INDEX_R16: u32 = 1 << 7;
pub const VARIANT_FLAG_COMPACTED: u32 = 1 << 8;
/// Fallback variant uses packed-attribute vertex layout (Hito 5B Tier-1 hook).
pub const VARIANT_FLAG_PACKED_ATTR: u32 = 1 << 9;
pub const KNOWN_VARIANT_FLAGS_MASK: u32 = 0x3FF;

pub const K_HR_FAIL: i32 = 0x8000_4005u32 as i32;
pub const K_HR_INVALID_ARG: i32 = 0x8007_0057u32 as i32;

// ---------------------------------------------------------------------------
// Topology helpers
// ---------------------------------------------------------------------------

#[inline]
pub const fn is_triangle_output_topology(output_topology: u16) -> bool {
    output_topology == 3
}

#[inline]
pub const fn is_line_output_topology(output_topology: u16) -> bool {
    output_topology == 2
}

#[inline]
pub const fn is_supported_output_topology(output_topology: u16) -> bool {
    output_topology == 2 || output_topology == 3
}

#[inline]
pub const fn is_triangle_ms_topology(dxil_topology_raw: i64) -> bool {
    dxil_topology_raw == 2
}

#[inline]
pub const fn is_line_ms_topology(dxil_topology_raw: i64) -> bool {
    dxil_topology_raw == 1
}

#[inline]
pub const fn is_supported_ms_topology(dxil_topology_raw: i64) -> bool {
    dxil_topology_raw == 1 || dxil_topology_raw == 2
}

// ---------------------------------------------------------------------------
// Metadata structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MsInfo {
    pub kind: String,
    pub sm_major: i64,
    pub sm_minor: i64,
    pub ntx: i64,
    pub nty: i64,
    pub ntz: i64,
    pub max_verts: i64,
    pub max_prims: i64,
    /// `1` = line, `2` = triangle in DXIL metadata.
    pub topology_raw: i64,
    pub triangle: bool,
    pub is_line: bool,
    pub payload_bytes: u32,
    pub shader_flags: i64,
    pub has_native16_types: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AsInfo {
    pub kind: String,
    pub sm_major: i64,
    pub sm_minor: i64,
    pub ntx: i64,
    pub nty: i64,
    pub ntz: i64,
    pub payload_bytes: u32,
    pub shader_flags: i64,
    pub has_native16_types: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MsMeta {
    pub numthreads_x: u16,
    pub numthreads_y: u16,
    pub numthreads_z: u16,
    pub shader_max_verts: u16,
    pub shader_max_prims: u16,
    /// Registry topology code: `2` = LINE, `3` = TRIANGLE.
    pub output_topology: u16,
    pub payload_bytes: u32,
    pub needs_lower16: bool,
    pub parsed: bool,
}

/// 64-byte ABI 11 `VariantMeta` struct (matches `dxil_converter.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VariantMeta {
    pub max_verts: u32,
    pub max_prims: u32,
    pub vertex_bytes: u32,
    pub max_groups: u32,
    pub idx_region: u32,
    pub draw_args_offset: u32,
    pub trash_offset: u32,
    pub numthreads_x: u16,
    pub numthreads_y: u16,
    pub numthreads_z: u16,
    pub index_size: u16,
    pub flags: u32,
    pub cs_size: u32,
    pub vs_size: u32,
    pub cs_crc32: u32,
    pub vs_crc32: u32,
    pub reserved: [u32; 2],
}

impl VariantMeta {
    pub fn to_le_bytes(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[0..4].copy_from_slice(&self.max_verts.to_le_bytes());
        b[4..8].copy_from_slice(&self.max_prims.to_le_bytes());
        b[8..12].copy_from_slice(&self.vertex_bytes.to_le_bytes());
        b[12..16].copy_from_slice(&self.max_groups.to_le_bytes());
        b[16..20].copy_from_slice(&self.idx_region.to_le_bytes());
        b[20..24].copy_from_slice(&self.draw_args_offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.trash_offset.to_le_bytes());
        b[28..30].copy_from_slice(&self.numthreads_x.to_le_bytes());
        b[30..32].copy_from_slice(&self.numthreads_y.to_le_bytes());
        b[32..34].copy_from_slice(&self.numthreads_z.to_le_bytes());
        b[34..36].copy_from_slice(&self.index_size.to_le_bytes());
        b[36..40].copy_from_slice(&self.flags.to_le_bytes());
        b[40..44].copy_from_slice(&self.cs_size.to_le_bytes());
        b[44..48].copy_from_slice(&self.vs_size.to_le_bytes());
        b[48..52].copy_from_slice(&self.cs_crc32.to_le_bytes());
        b[52..56].copy_from_slice(&self.vs_crc32.to_le_bytes());
        b[56..60].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[60..64].copy_from_slice(&self.reserved[1].to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 64]) -> Self {
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        Self {
            max_verts: u32_at(0),
            max_prims: u32_at(4),
            vertex_bytes: u32_at(8),
            max_groups: u32_at(12),
            idx_region: u32_at(16),
            draw_args_offset: u32_at(20),
            trash_offset: u32_at(24),
            numthreads_x: u16_at(28),
            numthreads_y: u16_at(30),
            numthreads_z: u16_at(32),
            index_size: u16_at(34),
            flags: u32_at(36),
            cs_size: u32_at(40),
            vs_size: u32_at(44),
            cs_crc32: u32_at(48),
            vs_crc32: u32_at(52),
            reserved: [u32_at(56), u32_at(60)],
        }
    }
}

/// 208-byte ABI 11 `MetaFile` struct (matches `dxil_converter.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetaFile {
    pub magic: u32,
    pub version: u16,
    pub header_size: u16,
    pub convert_abi: u32,
    pub reserved0: u32,
    pub layout_hash: u64,
    pub mesh_group_id: u64,
    pub dxil_ms_hash: u64,
    pub dxil_ps_hash: u64,
    pub dxil_as_hash: u64,
    pub root_sig_hash: u64,
    pub fast: VariantMeta,
    pub fallback: VariantMeta,
    pub bundle_crc32: u32,
    /// When `dxil_as_hash != 0`: `[as_cs_size, as_cs_crc32, as_payload_bytes]`.
    ///
    /// When `dxil_as_hash == 0` (Hito 5B Tier-0 contract):
    /// `[tier0_vs_size, tier0_vs_crc32, 0]`, accessed through
    /// [`tier0_vs_meta`] / [`set_tier0_vs_meta`].
    pub reserved: [u32; 3],
}

/// Returns `(tier0_vs_size, tier0_vs_crc32)` for non-AS metas.
///
/// Returns `None` when `dxil_as_hash != 0` (the `reserved` words belong to the
/// amplification-shader contract) or when no Tier-0 VS artifact is recorded.
pub fn tier0_vs_meta(meta: &MetaFile) -> Option<(u32, u32)> {
    if meta.dxil_as_hash != 0 {
        return None;
    }
    let size = meta.reserved[0];
    let crc = meta.reserved[1];
    if size == 0 || crc == 0 {
        return None;
    }
    Some((size, crc))
}

/// Records the Tier-0 direct pull-VS `(size, crc32)` in `MetaFile::reserved`
/// (`reserved[2]` is cleared). Must only be used when `dxil_as_hash == 0`.
pub fn set_tier0_vs_meta(meta: &mut MetaFile, size: u32, crc: u32) {
    meta.reserved = [size, crc, 0];
}

impl MetaFile {
    pub fn to_le_bytes(&self) -> [u8; 208] {
        let mut b = [0u8; 208];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.header_size.to_le_bytes());
        b[8..12].copy_from_slice(&self.convert_abi.to_le_bytes());
        b[12..16].copy_from_slice(&self.reserved0.to_le_bytes());
        b[16..24].copy_from_slice(&self.layout_hash.to_le_bytes());
        b[24..32].copy_from_slice(&self.mesh_group_id.to_le_bytes());
        b[32..40].copy_from_slice(&self.dxil_ms_hash.to_le_bytes());
        b[40..48].copy_from_slice(&self.dxil_ps_hash.to_le_bytes());
        b[48..56].copy_from_slice(&self.dxil_as_hash.to_le_bytes());
        b[56..64].copy_from_slice(&self.root_sig_hash.to_le_bytes());
        b[64..128].copy_from_slice(&self.fast.to_le_bytes());
        b[128..192].copy_from_slice(&self.fallback.to_le_bytes());
        b[192..196].copy_from_slice(&self.bundle_crc32.to_le_bytes());
        b[196..200].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[200..204].copy_from_slice(&self.reserved[1].to_le_bytes());
        b[204..208].copy_from_slice(&self.reserved[2].to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 208]) -> Self {
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u64_at = |o: usize| {
            u64::from_le_bytes([
                b[o],
                b[o + 1],
                b[o + 2],
                b[o + 3],
                b[o + 4],
                b[o + 5],
                b[o + 6],
                b[o + 7],
            ])
        };
        let mut fast_b = [0u8; 64];
        fast_b.copy_from_slice(&b[64..128]);
        let mut fb_b = [0u8; 64];
        fb_b.copy_from_slice(&b[128..192]);
        Self {
            magic: u32_at(0),
            version: u16_at(4),
            header_size: u16_at(6),
            convert_abi: u32_at(8),
            reserved0: u32_at(12),
            layout_hash: u64_at(16),
            mesh_group_id: u64_at(24),
            dxil_ms_hash: u64_at(32),
            dxil_ps_hash: u64_at(40),
            dxil_as_hash: u64_at(48),
            root_sig_hash: u64_at(56),
            fast: VariantMeta::from_le_bytes(&fast_b),
            fallback: VariantMeta::from_le_bytes(&fb_b),
            bundle_crc32: u32_at(192),
            reserved: [u32_at(196), u32_at(200), u32_at(204)],
        }
    }
}

/// Computes the ABI 11 `bundle_crc32` over zeroed-CRC `MetaFile` + artifacts.
///
/// This is the legacy entry point (no Tier-0 pull-VS artifact); it is
/// equivalent to [`compute_bundle_crc_ex`] with `tier0_vs = None`.
pub fn compute_bundle_crc(
    meta: &MetaFile,
    fast_cs: &[u8],
    fast_vs: &[u8],
    fb_cs: &[u8],
    fb_vs: &[u8],
    as_cs: Option<&[u8]>,
) -> u32 {
    compute_bundle_crc_ex(meta, fast_cs, fast_vs, fb_cs, fb_vs, as_cs, None)
}

/// Like [`compute_bundle_crc`], optionally appending the Tier-0 pull-VS blob
/// last when `tier0_vs` is `Some` and non-empty. Passing `None` (or an empty
/// slice) preserves byte-for-byte parity with the legacy bundle CRC.
#[allow(clippy::too_many_arguments)]
pub fn compute_bundle_crc_ex(
    meta: &MetaFile,
    fast_cs: &[u8],
    fast_vs: &[u8],
    fb_cs: &[u8],
    fb_vs: &[u8],
    as_cs: Option<&[u8]>,
    tier0_vs: Option<&[u8]>,
) -> u32 {
    let mut meta_bytes = meta.to_le_bytes();
    meta_bytes[192..196].fill(0);
    let mut st = 0xFFFF_FFFFu32;
    st = crc32_ieee_update(st, &meta_bytes);
    if !fast_cs.is_empty() {
        st = crc32_ieee_update(st, fast_cs);
    }
    if !fast_vs.is_empty() {
        st = crc32_ieee_update(st, fast_vs);
    }
    if !fb_cs.is_empty() {
        st = crc32_ieee_update(st, fb_cs);
    }
    if !fb_vs.is_empty() {
        st = crc32_ieee_update(st, fb_vs);
    }
    if let Some(a) = as_cs {
        if !a.is_empty() {
            st = crc32_ieee_update(st, a);
        }
    }
    if let Some(t) = tier0_vs {
        if !t.is_empty() {
            st = crc32_ieee_update(st, t);
        }
    }
    st ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------------------
// Extraction helpers (LLVM text and binary DXBC)
// ---------------------------------------------------------------------------

/// Parses mesh shader tag 9 info from LLVM 3.7 IR text.
pub fn parse_ms_info(ms_ll_raw: &str) -> Result<MsInfo, DxilError> {
    let clean = strip_debug_info(ms_ll_raw);
    let m = IrModule::parse(&clean);
    let k = shader_kind_of(&m)?;
    let ei = entry_info_of(&m)?;
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;

    let mut ms_state = None;
    let mut flags = 0i64;
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            let st = md_items(m.md_at(r)?)?
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state tuple".into()))?;
            ms_state = Some(st);
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        }
        i += 2;
    }
    let st = ms_state.ok_or_else(|| DxilError::InvalidIr("no mesh shader state".into()))?;
    if st.len() < 4 {
        return Err(DxilError::InvalidIr("mesh shader state incomplete".into()));
    }
    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads tuple".into()))?;
    let mut dims = Vec::with_capacity(3);
    for x in dims_raw {
        dims.push(parse_int(&x)?);
    }
    while dims.len() < 3 {
        dims.push(1);
    }
    let max_verts = parse_int(&st[1])?;
    let max_prims = parse_int(&st[2])?;
    let topology_raw = parse_int(&st[3])?;
    let payload_bytes = if st.len() >= 5 {
        let pb = parse_int(&st[4])?;
        if pb > 0 && pb <= K_AS_MAX_PAYLOAD_BYTES as i64 {
            pb as u32
        } else {
            0
        }
    } else {
        0
    };

    Ok(MsInfo {
        kind: k.kind,
        sm_major: k.major,
        sm_minor: k.minor,
        ntx: dims[0],
        nty: dims[1],
        ntz: dims[2],
        max_verts,
        max_prims,
        topology_raw,
        triangle: topology_raw == 2,
        is_line: topology_raw == 1,
        payload_bytes,
        shader_flags: flags,
        has_native16_types: has_native16_types(&clean),
    })
}

/// Parses amplification shader tag 10 info from LLVM 3.7 IR text.
pub fn parse_as_info(as_ll_raw: &str) -> Result<AsInfo, DxilError> {
    let clean = strip_debug_info(as_ll_raw);
    let m = IrModule::parse(&clean);
    let k = shader_kind_of(&m)?;
    let ei = entry_info_of(&m)?;
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("AS: no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("AS: no shader flags".into()))?;

    let mut as_state = None;
    let mut flags = 0i64;
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 10 {
            let r = md_ref(&props[i + 1]).ok_or_else(|| {
                DxilError::InvalidIr("AS: invalid amplification state reference".into())
            })?;
            let st = md_items(m.md_at(r)?)?.ok_or_else(|| {
                DxilError::InvalidIr("AS: invalid amplification state tuple".into())
            })?;
            as_state = Some(st);
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        }
        i += 2;
    }
    let st = as_state
        .filter(|s| s.len() >= 2)
        .ok_or_else(|| DxilError::InvalidIr("AS: amplification shader state incomplete".into()))?;
    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("AS: invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("AS: invalid numthreads tuple".into()))?;
    let mut dims = Vec::with_capacity(3);
    for x in dims_raw {
        dims.push(parse_int(&x)?);
    }
    while dims.len() < 3 {
        dims.push(1);
    }
    let pb = parse_int(&st[1])?;
    if pb < 0 || pb > K_AS_MAX_PAYLOAD_BYTES as i64 {
        return Err(DxilError::PayloadOutOfRange {
            actual: pb,
            max: K_AS_MAX_PAYLOAD_BYTES,
        });
    }

    Ok(AsInfo {
        kind: k.kind,
        sm_major: k.major,
        sm_minor: k.minor,
        ntx: dims[0],
        nty: dims[1],
        ntz: dims[2],
        payload_bytes: pb as u32,
        shader_flags: flags,
        has_native16_types: has_native16_types(&clean),
    })
}

/// Parses `MsMeta` from LLVM 3.7 disassembly text (mirrors `ms_meta.cpp::ParseMsDisassembly`).
pub fn parse_ms_disassembly(text: &str) -> Result<MsMeta, DxilError> {
    let info = parse_ms_info(text)?;
    if info.kind != "ms" {
        return Err(DxilError::InvalidIr(format!(
            "not a mesh shader ({})",
            info.kind
        )));
    }
    if info.topology_raw != 1 && info.topology_raw != 2 {
        return Err(DxilError::InvalidTopology(info.topology_raw as u32));
    }
    if info.ntx < 1
        || info.nty < 1
        || info.ntz < 1
        || info.ntx > 1024
        || info.nty > 1024
        || info.ntz > 1024
        || info.ntx * info.nty * info.ntz > 1024
    {
        return Err(DxilError::InvalidIr("numthreads out of range".into()));
    }
    if info.max_verts < 1 || info.max_verts > 256 || info.max_prims < 1 || info.max_prims > 256 {
        return Err(DxilError::InvalidIr("max_verts/max_prims out of range".into()));
    }
    Ok(MsMeta {
        numthreads_x: info.ntx as u16,
        numthreads_y: info.nty as u16,
        numthreads_z: info.ntz as u16,
        shader_max_verts: info.max_verts as u16,
        shader_max_prims: info.max_prims as u16,
        output_topology: if info.topology_raw == 1 { 2 } else { 3 },
        payload_bytes: info.payload_bytes,
        needs_lower16: info.has_native16_types || (info.shader_flags & 0x20) != 0,
        parsed: true,
    })
}

/// Extracts `MsMeta` directly from a DXBC container (`PSV0` + `SFI0` fast path,
/// with pure-Rust `DXIL` bitcode metadata tag 9 fallback and payload extraction).
pub fn extract_ms_meta_from_dxbc(bytecode: &[u8]) -> Result<MsMeta, DxilError> {
    let container = DxbcContainer::parse(bytecode)?;
    let sfi_low_prec = container
        .find_part(b"SFI0")
        .and_then(|p| parse_sfi0(p).ok())
        .map(sfi0_has_low_precision)
        .unwrap_or(false);

    if let Some(psv_bytes) = container.find_part(b"PSV0") {
        if let Ok(psv) = parse_psv0(psv_bytes) {
            if psv.stage == 13
                && (psv.mesh_output_topology == 1 || psv.mesh_output_topology == 2)
                && psv.info_size >= 48
            {
                let [ntx, nty, ntz] = psv.num_threads;
                let max_v = psv.max_output_vertices;
                let max_p = psv.max_output_primitives;
                if (1..=1024).contains(&ntx)
                    && (1..=1024).contains(&nty)
                    && (1..=1024).contains(&ntz)
                    && (ntx as u64) * (nty as u64) * (ntz as u64) <= 1024
                    && (1..=256).contains(&max_v)
                    && (1..=256).contains(&max_p)
                {
                    let payload_bytes = if psv.payload_bytes_raw <= K_AS_MAX_PAYLOAD_BYTES {
                        psv.payload_bytes_raw
                    } else {
                        0
                    };
                    return Ok(MsMeta {
                        numthreads_x: ntx as u16,
                        numthreads_y: nty as u16,
                        numthreads_z: ntz as u16,
                        shader_max_verts: max_v,
                        shader_max_prims: max_p,
                        output_topology: if psv.mesh_output_topology == 1 { 2 } else { 3 },
                        payload_bytes,
                        needs_lower16: sfi_low_prec,
                        parsed: true,
                    });
                }
            } else if psv.stage != 13 {
                return Err(DxilError::InvalidIr(format!(
                    "PSV0 stage {} is not a mesh shader (13)",
                    psv.stage
                )));
            }
        }
    }

    // Fallback: decode DXIL bitcode metadata tag 9 directly.
    let (_hdr, bc) = container.dxil_bitcode()?;
    let bs = Bitstream::parse(bc)?;
    let module = BitcodeModule::decode(&bs)?;
    let (kind, _maj, _min, [ntx, nty, ntz], max_v, max_p, topo, payload_bytes, flags) =
        module.extract_ms_state()?;
    if kind != "ms" {
        return Err(DxilError::InvalidIr(format!("not a mesh shader ({kind})")));
    }
    if topo != 1 && topo != 2 {
        return Err(DxilError::InvalidTopology(topo as u32));
    }
    if !(1..=1024).contains(&ntx)
        || !(1..=1024).contains(&nty)
        || !(1..=1024).contains(&ntz)
        || ntx * nty * ntz > 1024
        || !(1..=256).contains(&max_v)
        || !(1..=256).contains(&max_p)
    {
        return Err(DxilError::InvalidIr("MS metadata limits out of range".into()));
    }
    Ok(MsMeta {
        numthreads_x: ntx as u16,
        numthreads_y: nty as u16,
        numthreads_z: ntz as u16,
        shader_max_verts: max_v as u16,
        shader_max_prims: max_p as u16,
        output_topology: if topo == 1 { 2 } else { 3 },
        payload_bytes,
        needs_lower16: sfi_low_prec || module.has_native16_types() || (flags & 0x20) != 0,
        parsed: true,
    })
}

/// Extracts `AsInfo` directly from a DXBC container's DXIL bitcode metadata tag 10.
pub fn extract_as_info_from_dxbc(bytecode: &[u8]) -> Result<AsInfo, DxilError> {
    let container = DxbcContainer::parse(bytecode)?;
    let (_hdr, bc) = container.dxil_bitcode()?;
    let bs = Bitstream::parse(bc)?;
    let module = BitcodeModule::decode(&bs)?;
    let (kind, sm_major, sm_minor, [ntx, nty, ntz], payload_bytes, shader_flags) =
        module.extract_as_state()?;
    if kind != "as" {
        return Err(DxilError::InvalidIr(format!(
            "not an amplification shader ({kind})"
        )));
    }
    Ok(AsInfo {
        kind,
        sm_major,
        sm_minor,
        ntx,
        nty,
        ntz,
        payload_bytes,
        shader_flags,
        has_native16_types: module.has_native16_types(),
    })
}

// ---------------------------------------------------------------------------
// ShouldPreferDirectR16
// ---------------------------------------------------------------------------

/// Selects `FAST_R16_DIRECT` (`true`) vs `FAST_R16_COMPACTED` (`false`),
/// honoring an explicit mode override (`"direct"`, `"compacted"`, or `"auto"`).
pub fn should_prefer_direct_r16_with_mode(ms_ll: &str, mode_override: Option<&str>) -> bool {
    if let Some(raw) = mode_override {
        let mode = raw.trim().to_ascii_lowercase();
        if mode == "direct" {
            return true;
        }
        if mode == "compacted" {
            return false;
        }
    }
    let has_wave_or_atomic =
        ms_ll.contains("@dx.op.wave") || ms_ll.contains("@dx.op.atomicBinOp");
    if has_wave_or_atomic {
        return false;
    }
    let clean = strip_debug_info(ms_ll);
    let m = IrModule::parse(&clean);
    let Ok(ei) = entry_info_of(&m) else {
        return false;
    };
    let Ok(fn_name) = entry_fn_name(&ei.eitems[0]) else {
        return false;
    };
    let define = format!("define void @{fn_name}()");
    let Some(start) = m.lines.iter().position(|ln| ln.starts_with(&define)) else {
        return false;
    };
    let Some(end) = m.lines[start..].iter().position(|ln| ln.starts_with('}')).map(|r| start + r)
    else {
        return false;
    };
    if start < end {
        call_post_dominates(&m.lines[start + 1..end], "@dx.op.setMeshOutputCounts(")
    } else {
        false
    }
}

/// Selects `FAST_R16_DIRECT` (`true`) vs `FAST_R16_COMPACTED` (`false`),
/// honoring `MESH_HYBRID_FAST_R16_MODE=direct|compacted|auto`.
pub fn should_prefer_direct_r16(ms_ll: &str) -> bool {
    let env = std::env::var("MESH_HYBRID_FAST_R16_MODE").ok();
    should_prefer_direct_r16_with_mode(ms_ll, env.as_deref())
}

/// Convenience helper: decodes binary DXBC/DXIL in pure Rust and calls `should_prefer_direct_r16`.
pub fn should_prefer_direct_r16_from_dxbc(ms_dxbc: &[u8]) -> Result<bool, DxilError> {
    let ll = crate::ir::disassemble_dxbc_to_ll(ms_dxbc)?;
    Ok(should_prefer_direct_r16(&ll))
}

// ---------------------------------------------------------------------------
// VariantMeta & Cache validation (port of dxil_converter.cpp)
// ---------------------------------------------------------------------------

pub fn validate_variant_basic(v: &VariantMeta, is_fast: bool) -> Result<(), DxilError> {
    let err = |msg: &str| Err(DxilError::MetaValidation(msg.to_string()));
    if v.reserved[0] != 0 || v.reserved[1] != 0 {
        return err("variant reserved field non-zero");
    }
    if (v.flags & !KNOWN_VARIANT_FLAGS_MASK) != 0 {
        return err("variant flags have unknown bits");
    }
    let nan_free = (v.flags & VARIANT_FLAG_NAN_FREE_FAST) != 0;
    let nan_sanitized = (v.flags & VARIANT_FLAG_NAN_SANITIZED) != 0;
    let index_r16 = (v.flags & VARIANT_FLAG_INDEX_R16) != 0;
    let compacted = (v.flags & VARIANT_FLAG_COMPACTED) != 0;
    let avail = (v.flags & VARIANT_FLAG_AVAILABLE) != 0;
    let index_only = (v.flags & VARIANT_FLAG_INDEX_ONLY) != 0;
    let need_fast = VARIANT_FLAG_AVAILABLE | VARIANT_FLAG_INDEX_ONLY;

    if nan_free {
        if !is_fast {
            return err("NAN_FREE_FAST flag invalid on fallback variant");
        }
        if nan_sanitized {
            return err("NAN_FREE_FAST conflicts with NAN_SANITIZED");
        }
        if (v.flags & need_fast) != need_fast {
            return err("NAN_FREE_FAST requires AVAILABLE|INDEX_ONLY");
        }
    }
    if index_r16 {
        if !is_fast {
            return err("INDEX_R16 flag invalid on fallback variant");
        }
        if (v.flags & need_fast) != need_fast {
            return err("INDEX_R16 requires AVAILABLE|INDEX_ONLY");
        }
    }
    if compacted {
        if !is_fast {
            return err("COMPACTED flag invalid on fallback variant");
        }
        if (v.flags & need_fast) != need_fast {
            return err("COMPACTED requires AVAILABLE|INDEX_ONLY");
        }
    }
    if (v.flags & VARIANT_FLAG_PACKED_ATTR) != 0 && is_fast {
        return err("PACKED_ATTR flag invalid on fast variant");
    }
    if is_fast {
        if avail != index_only {
            return err("fast variant AVAILABLE/INDEX_ONLY incoherent");
        }
        if !avail {
            if v.cs_size != 0 || v.vs_size != 0 {
                return err("unavailable fast variant has artifact sizes");
            }
            if v.index_size != 0 && v.index_size != 2 && v.index_size != 4 {
                return err("variant index_size must be 0, 2 or 4");
            }
            return Ok(());
        }
        if v.vertex_bytes != 0 || v.cs_size == 0 || v.vs_size == 0 {
            return err("fast variant missing artifacts or vertex_bytes != 0");
        }
        if v.index_size != 2 && v.index_size != 4 {
            return err("variant index_size must be 2 or 4");
        }
        if index_r16 && v.index_size != 2 {
            return err("INDEX_R16 requires index_size == 2");
        }
        if !index_r16 && v.index_size != 4 {
            return err("fast non-R16 variant requires index_size == 4");
        }
    } else {
        if !avail {
            return err("fallback variant not AVAILABLE");
        }
        if v.cs_size == 0 || v.vs_size == 0 {
            return err("fallback variant missing artifacts");
        }
        if v.vertex_bytes == 0 {
            return err("fallback variant vertex_bytes == 0");
        }
        if v.index_size != 4 {
            return err("fallback variant index_size must be 4");
        }
        if !nan_sanitized {
            return err("fallback variant missing NAN_SANITIZED");
        }
    }

    if v.draw_args_offset != K_DRAW_ARGS_OFFSET || v.trash_offset != K_TRASH_OFFSET {
        return err("variant scratch offsets mismatch");
    }
    if v.max_verts < 1 || v.max_verts > 256 {
        return err("variant max_verts out of range");
    }
    if v.max_prims < 1 || v.max_prims > 256 {
        return err("variant max_prims out of range");
    }
    if v.numthreads_x == 0 || v.numthreads_y == 0 || v.numthreads_z == 0 {
        return err("variant numthreads must be > 0");
    }

    let cap = K_SCRATCH_CAP as u64;
    let max_verts = v.max_verts as u64;
    let max_prims = v.max_prims as u64;
    let vertex_bytes = v.vertex_bytes as u64;
    let fast_compacted = is_fast && (compacted || index_r16);

    let (exp_groups, exp_region) = if fast_compacted {
        if vertex_bytes != 0 {
            return err("compacted variant requires vertex_bytes == 0");
        }
        let idx_product = (v.max_groups as u64) * max_verts;
        if idx_product > 0x7FFF_FFFF {
            return err("compacted max_groups*max_verts overflows i32 index");
        }
        if v.index_size == 2 {
            if max_verts == 0 || max_verts > 65536 {
                return err("compacted R16 max_verts out of uint16 range");
            }
            if idx_product > 65536 {
                return err("compacted R16 max_groups*max_verts exceeds uint16 index range");
            }
        }
        let idx_bytes = max_prims * 3 * (v.index_size as u64);
        let mut group_limit = K_MAX_FAST_GROUPS as u64;
        if v.index_size == 2 {
            group_limit = group_limit.min(65536 / max_verts);
        }
        let mut eg = (cap / idx_bytes).min(group_limit);
        if eg == 0 {
            return err("variant max_groups zero");
        }
        let mut er = (eg * idx_bytes + 255) & !255;
        while eg > 0 && er > cap {
            eg -= 1;
            er = (eg * idx_bytes + 255) & !255;
        }
        if eg == 0 {
            return err("variant max_groups zero after layout adjust");
        }
        (eg, er)
    } else {
        let check_non_compacted = |bpp: u64| -> Option<(u64, u64)> {
            let ib = max_prims * bpp;
            if vertex_bytes > cap || (vertex_bytes != 0 && max_verts > cap / vertex_bytes) {
                return None;
            }
            let vb = max_verts * vertex_bytes;
            let denom = ib.checked_add(vb)?;
            if denom == 0 || denom > cap {
                return None;
            }
            let mut eg = cap / denom;
            if eg == 0 {
                return None;
            }
            let er = (eg * ib + 255) & !255;
            while eg > 0 && er + eg * vb > cap {
                eg -= 1;
            }
            if eg == 0 {
                return None;
            }
            Some((eg, er))
        };
        let (mut eg, mut er) = check_non_compacted(12)
            .ok_or_else(|| DxilError::MetaValidation("variant scratch layout exceeds capacity".into()))?;
        if !is_fast && (v.max_groups as u64 != eg || v.idx_region as u64 != er) {
            if let Some((lg, lr)) = check_non_compacted(8) {
                if v.max_groups as u64 == lg && v.idx_region as u64 == lr {
                    eg = lg;
                    er = lr;
                }
            }
        }
        (eg, er)
    };

    if v.max_groups as u64 != exp_groups {
        return err("variant max_groups incoherent with scratch layout");
    }
    if v.idx_region as u64 != exp_region {
        return err("variant idx_region incoherent with scratch layout");
    }
    if let Some(limit) = u64::MAX.checked_div(vertex_bytes) {
        let prod = (v.max_groups as u64) * max_verts;
        if prod > limit || prod * vertex_bytes > cap {
            return err("variant scratch layout overflow");
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheMatchRequest {
    pub dxil_ms_hash: u64,
    pub dxil_ps_hash: u64,
    pub root_sig_hash: u64,
    pub eff_ms: u64,
    pub eff_ps: u64,
    pub eff_as: u64,
    pub output_topology: u16,
    pub allow_fast: bool,
    pub force_fallback: bool,
    pub allow_nan_free_fast: bool,
}

pub fn cache_meta_matches_request(meta: &MetaFile, req: &CacheMatchRequest) -> bool {
    let want_ms = if req.dxil_ms_hash != 0 {
        req.dxil_ms_hash
    } else {
        req.eff_ms
    };
    let want_ps = if req.dxil_ps_hash != 0 {
        req.dxil_ps_hash
    } else {
        req.eff_ps
    };
    if want_ms != 0 && meta.dxil_ms_hash != want_ms {
        return false;
    }
    if want_ps != 0 && meta.dxil_ps_hash != want_ps {
        return false;
    }
    if req.root_sig_hash != 0 && meta.root_sig_hash != req.root_sig_hash {
        return false;
    }
    if meta.dxil_as_hash != req.eff_as {
        return false;
    }
    let wants_fast = req.allow_fast
        && !req.force_fallback
        && req.eff_as == 0
        && is_triangle_output_topology(req.output_topology);
    let cached_nan_free = (meta.fast.flags & VARIANT_FLAG_NAN_FREE_FAST) != 0;
    let cached_nan_san = (meta.fast.flags & VARIANT_FLAG_NAN_SANITIZED) != 0;
    let fb_nan_free = (meta.fallback.flags & VARIANT_FLAG_NAN_FREE_FAST) != 0;
    let fb_nan_san = (meta.fallback.flags & VARIANT_FLAG_NAN_SANITIZED) != 0;
    if fb_nan_free || !fb_nan_san {
        return false;
    }
    if req.eff_as != 0 && meta.reserved[0] == 0 {
        return false;
    }
    if wants_fast {
        let need = VARIANT_FLAG_AVAILABLE | VARIANT_FLAG_INDEX_ONLY;
        if (meta.fast.flags & need) != need {
            return false;
        }
        if req.allow_nan_free_fast {
            if !cached_nan_free || cached_nan_san {
                return false;
            }
        } else if cached_nan_free || !cached_nan_san {
            return false;
        }
    } else if cached_nan_free {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS_TRI_FIXTURE: &str = "\
define void @main() {\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  ret void\n\
}\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}\n\
!15 = !{i32 128, i32 1, i32 1}\n";

    #[test]
    fn scratch_constants_match_abi11() {
        // v0.10.12: scratch layout compacted to 48 MiB.
        assert_eq!(K_SCRATCH_CAP, 48 << 20);
        assert_eq!(K_DRAW_ARGS_OFFSET, 48 << 20);
        assert_eq!(K_AS_HEADER_OFFSET, 0x0311_0000);
        assert_eq!(K_AS_WORKLIST_OFFSET, 0x0311_0100);
        assert_eq!(K_AS_PAYLOAD_POOL_OFFSET, 0x0351_0100);
        assert_eq!(K_MAX_FAST_GROUPS, 3264);
        assert_eq!(K_SCRATCH_TOTAL, 0x0451_0100);
        assert_eq!(K_SCRATCH_TOTAL, K_AS_PAYLOAD_POOL_OFFSET + K_AS_PAYLOAD_POOL_BYTES);
        // Shared VS params record fits the free 240 B gap before the count.
        assert_eq!(
            K_EMU_VS_PARAMS_OFFSET,
            K_DRAW_ARGS_OFFSET + K_MAX_FAST_GROUPS * K_INDIRECT_DRAW_ARG_STRIDE
        );
        const {
            assert!(K_EMU_VS_PARAMS_OFFSET >= K_DRAW_ARGS_OFFSET);
            assert!(K_EMU_VS_PARAMS_OFFSET + 32 <= K_INDIRECT_COUNT_OFFSET);
            assert!(
                K_EMU_VS_PARAMS_OFFSET + 32
                    <= K_DRAW_ARGS_OFFSET + K_DRAW_ARGS_REGION_BYTES
            );
        }
    }

    #[test]
    fn meta_file_and_variant_meta_roundtrip() {
        let mut mf = MetaFile {
            magic: K_META_MAGIC,
            version: K_META_VERSION,
            header_size: K_META_HEADER_SIZE as u16,
            convert_abi: crate::CONVERT_ABI_CURRENT,
            layout_hash: 0x1122_3344_5566_7788,
            dxil_as_hash: 0xAABB,
            reserved: [300, 0x1234_5678, 128],
            ..Default::default()
        };
        mf.fast.max_verts = 64;
        mf.fast.max_prims = 126;
        mf.fast.index_size = 2;
        mf.fallback.vertex_bytes = 32;
        mf.bundle_crc32 = compute_bundle_crc(&mf, b"fcs", b"fvs", b"bcs", b"bvs", Some(b"acs"));

        let bytes = mf.to_le_bytes();
        assert_eq!(bytes.len(), 208);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), K_META_MAGIC);
        assert_eq!(u32::from_le_bytes(bytes[192..196].try_into().unwrap()), mf.bundle_crc32);
        let back = MetaFile::from_le_bytes(&bytes);
        assert_eq!(back, mf);
    }

    #[test]
    fn should_prefer_direct_r16_heuristics_and_override() {
        assert!(should_prefer_direct_r16_with_mode(MS_TRI_FIXTURE, Some("auto")));
        assert!(!should_prefer_direct_r16_with_mode(MS_TRI_FIXTURE, Some("compacted")));
        let with_wave = format!("{MS_TRI_FIXTURE}; @dx.op.waveAllOp\n");
        assert!(!should_prefer_direct_r16_with_mode(&with_wave, Some("auto")));
        assert!(should_prefer_direct_r16_with_mode(&with_wave, Some("direct")));
    }

    #[test]
    fn validate_variant_basic_accepts_direct_compacted_and_line() {
        let fast_r16_direct = VariantMeta {
            max_verts: 64,
            max_prims: 126,
            vertex_bytes: 0,
            max_groups: 1024,
            idx_region: 774_144,
            draw_args_offset: K_DRAW_ARGS_OFFSET,
            trash_offset: K_TRASH_OFFSET,
            numthreads_x: 128,
            numthreads_y: 1,
            numthreads_z: 1,
            index_size: 2,
            flags: VARIANT_FLAG_AVAILABLE
                | VARIANT_FLAG_INDEX_ONLY
                | VARIANT_FLAG_INDEX_R16
                | VARIANT_FLAG_NAN_FREE_FAST,
            cs_size: 100,
            vs_size: 200,
            ..Default::default()
        };
        assert!(validate_variant_basic(&fast_r16_direct, true).is_ok());

        let mut fast_r16_compacted = fast_r16_direct;
        fast_r16_compacted.flags |= VARIANT_FLAG_COMPACTED;
        assert!(validate_variant_basic(&fast_r16_compacted, true).is_ok());

        // LINE fallback (8 B/prim).
        let idx_per_g = 12u64 * 8;
        let vtx_per_g = 8u64 * 16;
        let cap = K_SCRATCH_CAP as u64;
        let mut mg = cap / (idx_per_g + vtx_per_g);
        let ir = (mg * idx_per_g + 255) & !255;
        while mg > 0 && ir + mg * vtx_per_g > cap {
            mg -= 1;
        }
        let mut fb_line = VariantMeta {
            max_verts: 8,
            max_prims: 12,
            vertex_bytes: 16,
            max_groups: mg as u32,
            idx_region: ir as u32,
            draw_args_offset: K_DRAW_ARGS_OFFSET,
            trash_offset: K_TRASH_OFFSET,
            numthreads_x: 32,
            numthreads_y: 1,
            numthreads_z: 1,
            index_size: 4,
            flags: VARIANT_FLAG_AVAILABLE | VARIANT_FLAG_NAN_SANITIZED | VARIANT_FLAG_AMPLIFICATION,
            cs_size: 100,
            vs_size: 200,
            ..Default::default()
        };
        assert!(validate_variant_basic(&fb_line, false).is_ok());

        // PACKED_ATTR is a fallback-only flag (Tier-1 packed vertex scratch).
        fb_line.flags |= VARIANT_FLAG_PACKED_ATTR;
        assert!(validate_variant_basic(&fb_line, false).is_ok());
        let mut fast_packed = fast_r16_direct;
        fast_packed.flags |= VARIANT_FLAG_PACKED_ATTR;
        assert!(validate_variant_basic(&fast_packed, true).is_err());
    }

    #[test]
    fn tier0_meta_contract_and_bundle_crc_ex() {
        let mut mf = MetaFile {
            magic: K_META_MAGIC,
            version: K_META_VERSION,
            header_size: K_META_HEADER_SIZE as u16,
            convert_abi: crate::CONVERT_ABI_CURRENT,
            ..Default::default()
        };
        assert_eq!(tier0_vs_meta(&mf), None);
        set_tier0_vs_meta(&mut mf, 1234, 0xABCD_EF01);
        assert_eq!(mf.reserved, [1234, 0xABCD_EF01, 0]);
        assert_eq!(tier0_vs_meta(&mf), Some((1234, 0xABCD_EF01)));

        // With AS present the reserved words stay AS-owned.
        let mut as_mf = mf;
        as_mf.dxil_as_hash = 1;
        assert_eq!(tier0_vs_meta(&as_mf), None);

        let legacy = compute_bundle_crc(&mf, b"fcs", b"fvs", b"bcs", b"bvs", Some(b"acs"));
        assert_eq!(
            legacy,
            compute_bundle_crc_ex(&mf, b"fcs", b"fvs", b"bcs", b"bvs", Some(b"acs"), None)
        );
        assert_eq!(
            legacy,
            compute_bundle_crc_ex(
                &mf,
                b"fcs",
                b"fvs",
                b"bcs",
                b"bvs",
                Some(b"acs"),
                Some(&[])
            )
        );
        let with_tier0 = compute_bundle_crc_ex(
            &mf,
            b"fcs",
            b"fvs",
            b"bcs",
            b"bvs",
            Some(b"acs"),
            Some(b"tier0-vs"),
        );
        assert_ne!(legacy, with_tier0);
    }
}

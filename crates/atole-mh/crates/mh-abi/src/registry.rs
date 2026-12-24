//! Binary contract `mesh_registry.bin` v1 (ABI 11) and O(1) lookup table.
//!
//! Byte-for-byte mirror of `refs/mesh-hybrid-cpp/shared/mesh_registry.h`,
//! `refs/mesh-hybrid-cpp/src/proxy/registry_loader.{h,cpp}`, and
//! `refs/mesh-hybrid-cpp/tools/registry_schema.py`.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;

use crate::crc32::crc32_ieee;
use crate::hash::mix64;

// ---------------------------------------------------------------------------
// Global constants (§4.1, §4.2, §4.4, §4.5)
// ---------------------------------------------------------------------------
pub const MREG_MAGIC: u32 = 0x4745_524D; // "MREG" LE
pub const MREG_VERSION: u16 = 1;
pub const MREG_HEADER_SIZE: u16 = 56;
pub const MREG_ENTRY_SIZE: u32 = 184;

pub const MREG_ENTRIES_OFFSET: u32 = 56;
pub const MREG_INDEX_EMPTY: u32 = 0xFFFF_FFFF;
pub const MREG_NO_NAME: u32 = 0xFFFF_FFFF;

pub const LAYOUT_MAGIC: u32 = 0x594C_484D; // "MHLY" LE
pub const LAYOUT_VERSION: u16 = 1;
pub const LAYOUT_POLICY_NEEDS_LOWER16: u32 = 1;

/// Flag bits forcing full compute fallback (bits 0..=11 and bit 13).
pub const FALLBACK_REQUIRED_MASK: u32 = 0x2FFF;
/// Known `MregFlags` bits (0..=17).
pub const KNOWN_FLAGS_MASK: u32 = 0x0003_FFFF;
/// Known `MregHeaderFlags` bits (0..=2).
pub const HEADER_FLAGS_KNOWN_MASK: u32 = 0x7;

pub const VERTEX_ATTR_POSITION: u32 = 1 << 0;
pub const VERTEX_ATTR_NORMAL: u32 = 1 << 1;
pub const VERTEX_ATTR_TEXCOORD: u32 = 1 << 2;
pub const VERTEX_ATTR_TANGENT: u32 = 1 << 3;
pub const VERTEX_ATTR_BITANGENT: u32 = 1 << 4;
pub const VERTEX_ATTR_KNOWN_MASK: u32 = 0x1F;

/// Current converter ABI version (matches `mh::registry::kConvertAbiCurrent`).
pub const CONVERT_ABI_CURRENT: u32 = 11;

pub const HEADER_CRC_OFFSET: usize = 44;
pub const ENTRY_CRC_OFFSET: usize = 128;

// ---------------------------------------------------------------------------
// Enums & bitflags
// ---------------------------------------------------------------------------
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MregClassification {
    Unknown = 0,
    StaticFastPath = 1,
    FullComputeFallback = 2,
    Rejected = 3,
}

impl MregClassification {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Unknown),
            1 => Some(Self::StaticFastPath),
            2 => Some(Self::FullComputeFallback),
            3 => Some(Self::Rejected),
            _ => None,
        }
    }
}

#[allow(non_snake_case)]
pub mod MregFlags {
    pub const SKINNING: u32 = 1 << 0;
    pub const MORPH: u32 = 1 << 1;
    pub const UNKNOWN_LAYOUT: u32 = 1 << 2;
    pub const LAYOUT_MISMATCH: u32 = 1 << 3;
    pub const UNKNOWN_GROUP: u32 = 1 << 4;
    pub const AMPLIFICATION: u32 = 1 << 5;
    pub const PER_PRIMITIVE_OUTPUTS: u32 = 1 << 6;
    pub const GROUPSHARED: u32 = 1 << 7;
    pub const BARRIERS_WAVE: u32 = 1 << 8;
    pub const UAV_WRITES: u32 = 1 << 9;
    pub const PAYLOAD: u32 = 1 << 10;
    pub const NONUNIFORM_THREAD_WRITE: u32 = 1 << 11;
    pub const NEEDS_LOWER16: u32 = 1 << 12;
    pub const SV_PRIMITIVE_ID_IN_PS: u32 = 1 << 13;
    pub const PSO_CREATE_FAILED: u32 = 1 << 14;
    pub const NAN_SANITIZED: u32 = 1 << 15;
    pub const INDEX_ONLY_FASTPATH: u32 = 1 << 16;
    pub const ASSET_VERIFIED: u32 = 1 << 17;
}

#[allow(non_snake_case)]
pub mod MregHeaderFlags {
    pub const INDEX_PRESENT: u32 = 1 << 0;
    pub const BLOBS_PRESENT: u32 = 1 << 1;
    pub const CRC32_VALID: u32 = 1 << 2;
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MregOutputTopology {
    Triangle = 3,
}

#[allow(non_snake_case)]
pub mod EntryInvalidBits {
    pub const CRC: u32 = 1 << 0;
    pub const OUTPUT_TOPOLOGY: u32 = 1 << 1;
    pub const INDEX_SIZE: u32 = 1 << 2;
    pub const UVI_SIZE: u32 = 1 << 3;
    pub const VERTEX_ATTR_MASK: u32 = 1 << 4;
    pub const NUM_THREADS: u32 = 1 << 5;
    pub const SHADER_MAX: u32 = 1 << 6;
    pub const BBOX: u32 = 1 << 7;
    pub const SPHERE_RADIUS: u32 = 1 << 8;
    pub const CLASSIFICATION: u32 = 1 << 9;
    pub const FLAGS: u32 = 1 << 10;
    pub const SPHERE_CENTER: u32 = 1 << 11;
    pub const NAME: u32 = 1 << 12;
}

#[allow(non_snake_case)]
pub mod ResolveReasonBits {
    pub const NONE: u32 = 0;
    pub const NOT_FOUND: u32 = 1 << 0;
    pub const ENTRY_INVALID_CRC: u32 = 1 << 1;
    pub const ENTRY_INVALID_DOMAIN: u32 = 1 << 2;
    pub const CLASSIFICATION_UNKNOWN: u32 = 1 << 3;
    pub const CLASSIFICATION_INVALID: u32 = 1 << 4;
    pub const REJECTED: u32 = 1 << 5;
    pub const FALLBACK_FLAGS: u32 = 1 << 6;
    pub const UNKNOWN_FLAGS: u32 = 1 << 7;
    pub const PSO_CREATE_FAILED: u32 = 1 << 8;
    pub const OUTPUT_TOPOLOGY: u32 = 1 << 9;
    pub const INVALID_HASHES: u32 = 1 << 10;
    pub const MESH_GROUP_ID_ZERO: u32 = 1 << 11;
    pub const ARTIFACT_MISSING: u32 = 1 << 12;
    pub const CONVERT_ABI_MISMATCH: u32 = 1 << 13;
    pub const AS_PRESENT: u32 = 1 << 14;
}

// ---------------------------------------------------------------------------
// Helpers matching shared/mesh_registry.h
// ---------------------------------------------------------------------------
#[inline]
pub const fn is_power_of_two(v: u32) -> bool {
    v != 0 && (v & (v - 1)) == 0
}

/// Initial open-addressing slot. Precondition: `capacity` is a power of two > 0.
#[inline]
pub const fn slot_for_layout_hash(layout_hash: u64, capacity: u32) -> u32 {
    (mix64(layout_hash) & ((capacity as u64) - 1)) as u32
}

/// Returns `true` if `flags` force `FULL_COMPUTE_FALLBACK`.
#[inline]
pub const fn is_fallback_required(flags: u32) -> bool {
    (flags & FALLBACK_REQUIRED_MASK) != 0
        || (flags & !KNOWN_FLAGS_MASK) != 0
        || (flags & MregFlags::PSO_CREATE_FAILED) != 0
}

// ---------------------------------------------------------------------------
// Binary structs with explicit little-endian encoding/decoding
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MregHeader {
    pub magic: u32,
    pub version: u16,
    pub header_size: u16,
    pub flags: u32,
    pub entry_count: u32,
    pub entry_size: u32,
    pub entries_offset: u32,
    pub index_offset: u32,
    pub index_capacity: u32,
    pub blobs_offset: u32,
    pub blobs_size: u32,
    pub total_size: u32,
    pub crc32: u32,
    pub reserved: [u32; 2],
}

impl MregHeader {
    pub fn to_le_bytes(&self) -> [u8; 56] {
        let mut b = [0u8; 56];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.header_size.to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b[12..16].copy_from_slice(&self.entry_count.to_le_bytes());
        b[16..20].copy_from_slice(&self.entry_size.to_le_bytes());
        b[20..24].copy_from_slice(&self.entries_offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.index_offset.to_le_bytes());
        b[28..32].copy_from_slice(&self.index_capacity.to_le_bytes());
        b[32..36].copy_from_slice(&self.blobs_offset.to_le_bytes());
        b[36..40].copy_from_slice(&self.blobs_size.to_le_bytes());
        b[40..44].copy_from_slice(&self.total_size.to_le_bytes());
        b[44..48].copy_from_slice(&self.crc32.to_le_bytes());
        b[48..52].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[52..56].copy_from_slice(&self.reserved[1].to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 56]) -> Self {
        Self {
            magic: read_u32(b, 0),
            version: read_u16(b, 4),
            header_size: read_u16(b, 6),
            flags: read_u32(b, 8),
            entry_count: read_u32(b, 12),
            entry_size: read_u32(b, 16),
            entries_offset: read_u32(b, 20),
            index_offset: read_u32(b, 24),
            index_capacity: read_u32(b, 28),
            blobs_offset: read_u32(b, 32),
            blobs_size: read_u32(b, 36),
            total_size: read_u32(b, 40),
            crc32: read_u32(b, 44),
            reserved: [read_u32(b, 48), read_u32(b, 52)],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MregIdentity {
    pub mesh_group_id: u64,
    pub layout_hash: u64,
    pub dxil_ms_hash: u64,
    pub dxil_ps_hash: u64,
    pub dxil_as_hash: u64,
    pub root_sig_hash: u64,
    pub asset_hash: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MregGeometry {
    pub vertex_stride: u32,
    pub vertex_count: u32,
    pub index_count: u32,
    pub meshlet_count: u32,
    pub unique_vertex_index_count: u32,
    pub primitive_index_count: u32,
    pub meshlet_subset_count: u32,
    pub index_subset_count: u32,
    pub last_meshlet_vert_count: u32,
    pub last_meshlet_prim_count: u32,
    pub vertex_attribute_mask: u32,
    pub index_size: u16,
    pub unique_vertex_index_size: u16,
    pub shader_max_verts: u16,
    pub shader_max_prims: u16,
    pub numthreads_x: u16,
    pub numthreads_y: u16,
    pub numthreads_z: u16,
    pub output_topology: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MregClassify {
    pub classification: u32,
    pub flags: u32,
    pub convert_abi: u32,
    pub entry_crc32: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MregLimits {
    pub bbox_min: [f32; 3],
    pub bbox_max: [f32; 3],
    pub sphere_center: [f32; 3],
    pub sphere_radius: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MregNameArtifact {
    pub name_offset: u32,
    pub name_length: u32,
    pub artifact_crc32: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MregEntry {
    pub identity: MregIdentity,
    pub geometry: MregGeometry,
    pub classify: MregClassify,
    pub limits: MregLimits,
    pub name_artifact: MregNameArtifact,
}

impl MregEntry {
    pub fn to_le_bytes(&self) -> [u8; 184] {
        let mut b = [0u8; 184];
        // Identity (0..56)
        b[0..8].copy_from_slice(&self.identity.mesh_group_id.to_le_bytes());
        b[8..16].copy_from_slice(&self.identity.layout_hash.to_le_bytes());
        b[16..24].copy_from_slice(&self.identity.dxil_ms_hash.to_le_bytes());
        b[24..32].copy_from_slice(&self.identity.dxil_ps_hash.to_le_bytes());
        b[32..40].copy_from_slice(&self.identity.dxil_as_hash.to_le_bytes());
        b[40..48].copy_from_slice(&self.identity.root_sig_hash.to_le_bytes());
        b[48..56].copy_from_slice(&self.identity.asset_hash.to_le_bytes());
        // Geometry (56..116)
        b[56..60].copy_from_slice(&self.geometry.vertex_stride.to_le_bytes());
        b[60..64].copy_from_slice(&self.geometry.vertex_count.to_le_bytes());
        b[64..68].copy_from_slice(&self.geometry.index_count.to_le_bytes());
        b[68..72].copy_from_slice(&self.geometry.meshlet_count.to_le_bytes());
        b[72..76].copy_from_slice(&self.geometry.unique_vertex_index_count.to_le_bytes());
        b[76..80].copy_from_slice(&self.geometry.primitive_index_count.to_le_bytes());
        b[80..84].copy_from_slice(&self.geometry.meshlet_subset_count.to_le_bytes());
        b[84..88].copy_from_slice(&self.geometry.index_subset_count.to_le_bytes());
        b[88..92].copy_from_slice(&self.geometry.last_meshlet_vert_count.to_le_bytes());
        b[92..96].copy_from_slice(&self.geometry.last_meshlet_prim_count.to_le_bytes());
        b[96..100].copy_from_slice(&self.geometry.vertex_attribute_mask.to_le_bytes());
        b[100..102].copy_from_slice(&self.geometry.index_size.to_le_bytes());
        b[102..104].copy_from_slice(&self.geometry.unique_vertex_index_size.to_le_bytes());
        b[104..106].copy_from_slice(&self.geometry.shader_max_verts.to_le_bytes());
        b[106..108].copy_from_slice(&self.geometry.shader_max_prims.to_le_bytes());
        b[108..110].copy_from_slice(&self.geometry.numthreads_x.to_le_bytes());
        b[110..112].copy_from_slice(&self.geometry.numthreads_y.to_le_bytes());
        b[112..114].copy_from_slice(&self.geometry.numthreads_z.to_le_bytes());
        b[114..116].copy_from_slice(&self.geometry.output_topology.to_le_bytes());
        // Classify (116..132)
        b[116..120].copy_from_slice(&self.classify.classification.to_le_bytes());
        b[120..124].copy_from_slice(&self.classify.flags.to_le_bytes());
        b[124..128].copy_from_slice(&self.classify.convert_abi.to_le_bytes());
        b[128..132].copy_from_slice(&self.classify.entry_crc32.to_le_bytes());
        // Limits (132..172)
        b[132..136].copy_from_slice(&self.limits.bbox_min[0].to_le_bytes());
        b[136..140].copy_from_slice(&self.limits.bbox_min[1].to_le_bytes());
        b[140..144].copy_from_slice(&self.limits.bbox_min[2].to_le_bytes());
        b[144..148].copy_from_slice(&self.limits.bbox_max[0].to_le_bytes());
        b[148..152].copy_from_slice(&self.limits.bbox_max[1].to_le_bytes());
        b[152..156].copy_from_slice(&self.limits.bbox_max[2].to_le_bytes());
        b[156..160].copy_from_slice(&self.limits.sphere_center[0].to_le_bytes());
        b[160..164].copy_from_slice(&self.limits.sphere_center[1].to_le_bytes());
        b[164..168].copy_from_slice(&self.limits.sphere_center[2].to_le_bytes());
        b[168..172].copy_from_slice(&self.limits.sphere_radius.to_le_bytes());
        // Name/Artifact (172..184)
        b[172..176].copy_from_slice(&self.name_artifact.name_offset.to_le_bytes());
        b[176..180].copy_from_slice(&self.name_artifact.name_length.to_le_bytes());
        b[180..184].copy_from_slice(&self.name_artifact.artifact_crc32.to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 184]) -> Self {
        Self {
            identity: MregIdentity {
                mesh_group_id: read_u64(b, 0),
                layout_hash: read_u64(b, 8),
                dxil_ms_hash: read_u64(b, 16),
                dxil_ps_hash: read_u64(b, 24),
                dxil_as_hash: read_u64(b, 32),
                root_sig_hash: read_u64(b, 40),
                asset_hash: read_u64(b, 48),
            },
            geometry: MregGeometry {
                vertex_stride: read_u32(b, 56),
                vertex_count: read_u32(b, 60),
                index_count: read_u32(b, 64),
                meshlet_count: read_u32(b, 68),
                unique_vertex_index_count: read_u32(b, 72),
                primitive_index_count: read_u32(b, 76),
                meshlet_subset_count: read_u32(b, 80),
                index_subset_count: read_u32(b, 84),
                last_meshlet_vert_count: read_u32(b, 88),
                last_meshlet_prim_count: read_u32(b, 92),
                vertex_attribute_mask: read_u32(b, 96),
                index_size: read_u16(b, 100),
                unique_vertex_index_size: read_u16(b, 102),
                shader_max_verts: read_u16(b, 104),
                shader_max_prims: read_u16(b, 106),
                numthreads_x: read_u16(b, 108),
                numthreads_y: read_u16(b, 110),
                numthreads_z: read_u16(b, 112),
                output_topology: read_u16(b, 114),
            },
            classify: MregClassify {
                classification: read_u32(b, 116),
                flags: read_u32(b, 120),
                convert_abi: read_u32(b, 124),
                entry_crc32: read_u32(b, 128),
            },
            limits: MregLimits {
                bbox_min: [read_f32(b, 132), read_f32(b, 136), read_f32(b, 140)],
                bbox_max: [read_f32(b, 144), read_f32(b, 148), read_f32(b, 152)],
                sphere_center: [read_f32(b, 156), read_f32(b, 160), read_f32(b, 164)],
                sphere_radius: read_f32(b, 168),
            },
            name_artifact: MregNameArtifact {
                name_offset: read_u32(b, 172),
                name_length: read_u32(b, 176),
                artifact_crc32: read_u32(b, 180),
            },
        }
    }
}

/// Computes the CRC-32 IEEE of an entry (184 B) with `entry_crc32` zeroed.
pub fn compute_entry_crc(entry: &MregEntry) -> u32 {
    let mut buf = entry.to_le_bytes();
    buf[ENTRY_CRC_OFFSET..ENTRY_CRC_OFFSET + 4].copy_from_slice(&[0u8; 4]);
    crc32_ieee(&buf)
}

/// Computes the global CRC-32 IEEE over `data` with bytes `[44..48]` zeroed.
pub fn compute_file_crc(data: &[u8]) -> u32 {
    let mut state = 0xFFFF_FFFFu32;
    let end_prefix = data.len().min(HEADER_CRC_OFFSET);
    state = crate::crc32::crc32_update(state, &data[..end_prefix]);
    if data.len() > HEADER_CRC_OFFSET {
        let zero_len = (data.len() - HEADER_CRC_OFFSET).min(4);
        state = crate::crc32::crc32_update(state, &[0u8; 4][..zero_len]);
    }
    if data.len() > HEADER_CRC_OFFSET + 4 {
        state = crate::crc32::crc32_update(state, &data[HEADER_CRC_OFFSET + 4..]);
    }
    state ^ 0xFFFF_FFFF
}

/// Error returned by `RegistryTable` parsing or building.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryError(pub String);

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RegistryError {}

/// Result of `RegistryTable::resolve`.
#[derive(Clone, Copy, Debug)]
pub struct Resolution<'a> {
    pub found: bool,
    pub entry: Option<&'a MregEntry>,
    pub entry_index: u32,
    pub input_classification: MregClassification,
    pub effective_classification: MregClassification,
    pub flags: u32,
    pub use_fast_path: bool,
    pub fallback_required: bool,
    pub rejected: bool,
    pub entry_invalid_mask: u32,
    pub reason_mask: u32,
    pub reason: &'static str,
}

impl Default for Resolution<'_> {
    fn default() -> Self {
        Self {
            found: false,
            entry: None,
            entry_index: MREG_INDEX_EMPTY,
            input_classification: MregClassification::Unknown,
            effective_classification: MregClassification::FullComputeFallback,
            flags: 0,
            use_fast_path: false,
            fallback_required: true,
            rejected: false,
            entry_invalid_mask: 0,
            reason_mask: ResolveReasonBits::NOT_FOUND,
            reason: "not_found",
        }
    }
}

/// Specification for serializing a `mesh_registry.bin` entry via [`RegistryTable::build_bytes`].
#[derive(Clone, Debug)]
pub struct RegistryEntrySpec {
    pub entry: MregEntry,
    pub name: Option<Vec<u8>>,
    pub auto_crc: bool,
    pub preserve_name_artifact: bool,
}

impl RegistryEntrySpec {
    pub fn new(entry: MregEntry) -> Self {
        Self {
            entry,
            name: None,
            auto_crc: true,
            preserve_name_artifact: false,
        }
    }

    pub fn with_name(mut self, name: impl Into<Vec<u8>>) -> Self {
        self.name = Some(name.into());
        self
    }
}

/// Validated, immutable in-memory view of `mesh_registry.bin` v1.
#[derive(Clone, Debug)]
pub struct RegistryTable {
    raw: Vec<u8>,
    header: MregHeader,
    entries: Vec<MregEntry>,
    slots: Vec<u32>,
    invalid_mask: Vec<u32>,
    invalid_entry_count: u32,
    bad_crc_entry_count: u32,
}

impl RegistryTable {
    /// Parses and validates a complete `mesh_registry.bin` buffer (§4.7).
    pub fn from_bytes(data: &[u8]) -> Result<Self, RegistryError> {
        let err = |msg: &str| Err(RegistryError(msg.to_string()));
        let real_size = data.len() as u64;
        if real_size < u64::from(MREG_HEADER_SIZE) {
            return err("truncated header");
        }

        let hdr_arr: &[u8; 56] = data[..56]
            .try_into()
            .map_err(|_| RegistryError("truncated header".to_string()))?;
        let h = MregHeader::from_le_bytes(hdr_arr);

        if h.magic != MREG_MAGIC {
            return err("invalid magic");
        }
        if h.version != MREG_VERSION {
            return err("unsupported version");
        }
        if h.header_size != MREG_HEADER_SIZE {
            return err("invalid header_size");
        }
        if h.entry_size != MREG_ENTRY_SIZE {
            return err("invalid entry_size");
        }
        if (h.flags & !HEADER_FLAGS_KNOWN_MASK) != 0 {
            return err("unknown header flags");
        }
        if (h.flags & MregHeaderFlags::CRC32_VALID) == 0 {
            return err("CRC32_VALID not set");
        }
        if h.reserved[0] != 0 || h.reserved[1] != 0 {
            return err("reserved header field non-zero");
        }
        if u64::from(h.total_size) != real_size {
            return err("total_size does not match real size");
        }
        if !h.total_size.is_multiple_of(8) {
            return err("total_size not multiple of 8");
        }

        let index_present = (h.flags & MregHeaderFlags::INDEX_PRESENT) != 0;
        if index_present != (h.entry_count > 0) {
            return err("INDEX_PRESENT incoherent with entry_count");
        }
        if h.entries_offset != MREG_ENTRIES_OFFSET {
            return err("entries_offset must be 56");
        }

        let expected_index_offset = u64::from(MREG_ENTRIES_OFFSET)
            + u64::from(h.entry_count) * u64::from(MREG_ENTRY_SIZE);
        if u64::from(h.index_offset) != expected_index_offset {
            return err("index_offset mismatch");
        }

        if h.entry_count == 0 {
            if h.index_capacity != 0 {
                return err("index_capacity must be 0 when entry_count==0");
            }
        } else {
            if !is_power_of_two(h.index_capacity) {
                return err("index_capacity must be power of two");
            }
            let min_cap = (2u64 * u64::from(h.entry_count)).max(8);
            if u64::from(h.index_capacity) < min_cap {
                return err("index_capacity too small");
            }
        }

        let index_end = expected_index_offset + u64::from(h.index_capacity) * 4;
        if index_end > real_size {
            return err("index table out of bounds");
        }

        let blobs_present = (h.flags & MregHeaderFlags::BLOBS_PRESENT) != 0;
        let data_end = if blobs_present {
            if h.blobs_offset == 0 || h.blobs_size == 0 {
                return err("BLOBS_PRESENT with empty blobs");
            }
            if !h.blobs_offset.is_multiple_of(8) {
                return err("blobs_offset not aligned to 8");
            }
            if u64::from(h.blobs_offset) != index_end {
                return err("blobs_offset mismatch");
            }
            let end = u64::from(h.blobs_offset) + u64::from(h.blobs_size);
            if end > real_size {
                return err("blobs section out of bounds");
            }
            end
        } else {
            if h.blobs_offset != 0 || h.blobs_size != 0 {
                return err("blobs fields non-zero without BLOBS_PRESENT");
            }
            index_end
        };

        let aligned_end = (data_end + 7) & !7;
        if aligned_end != real_size {
            return err("trailing padding size mismatch");
        }
        for &pad_b in &data[data_end as usize..real_size as usize] {
            if pad_b != 0 {
                return err("non-zero trailing padding");
            }
        }

        if compute_file_crc(data) != h.crc32 {
            return err("global crc32 mismatch");
        }

        let mut slots = Vec::with_capacity(h.index_capacity as usize);
        let mut slot_seen = vec![false; h.entry_count as usize];
        for i in 0..h.index_capacity {
            let off = h.index_offset as usize + (i as usize) * 4;
            let s = read_u32(data, off);
            if s != MREG_INDEX_EMPTY {
                if s >= h.entry_count {
                    return err("index slot out of range");
                }
                if slot_seen[s as usize] {
                    return err("duplicate slot reference");
                }
                slot_seen[s as usize] = true;
            }
            slots.push(s);
        }

        let blobs_offset = u64::from(h.blobs_offset);
        let mut entries = Vec::with_capacity(h.entry_count as usize);
        let mut masks = Vec::with_capacity(h.entry_count as usize);
        let mut seen_hashes = HashSet::with_capacity(h.entry_count as usize);
        let mut invalid_entry_count = 0u32;
        let mut bad_crc_entry_count = 0u32;

        for i in 0..h.entry_count {
            let off = h.entries_offset as usize + (i as usize) * (MREG_ENTRY_SIZE as usize);
            let entry_arr: &[u8; 184] = data[off..off + 184]
                .try_into()
                .map_err(|_| RegistryError("entry out of bounds".to_string()))?;
            let e = MregEntry::from_le_bytes(entry_arr);

            if !seen_hashes.insert(e.identity.layout_hash) {
                return err("duplicate layout_hash");
            }

            let na = &e.name_artifact;
            let mut name_bad = false;
            if na.name_offset != MREG_NO_NAME {
                if !blobs_present {
                    return err("name present without BLOBS_PRESENT");
                }
                let name_end = u64::from(na.name_offset) + u64::from(na.name_length);
                if name_end > u64::from(h.blobs_size) {
                    return err("name range out of blobs");
                }
                let name_abs = blobs_offset + u64::from(na.name_offset);
                if name_abs > real_size || u64::from(na.name_length) > real_size - name_abs {
                    return err("name range out of file");
                }
                if na.name_length != 0 {
                    let slice =
                        &data[name_abs as usize..(name_abs + u64::from(na.name_length)) as usize];
                    if core::str::from_utf8(slice).is_err() {
                        name_bad = true;
                    }
                }
            }

            let mut mask = 0u32;
            if compute_entry_crc(&e) != e.classify.entry_crc32 {
                mask |= EntryInvalidBits::CRC;
                bad_crc_entry_count += 1;
            }
            if name_bad {
                mask |= EntryInvalidBits::NAME;
            }
            mask |= entry_domain_invalid_mask(&e);
            if mask != 0 {
                invalid_entry_count += 1;
            }
            masks.push(mask);
            entries.push(e);
        }

        // Every VALID entry must be reachable by linear probing from SlotForLayoutHash.
        if h.entry_count > 0 && h.index_capacity > 0 {
            let cap = h.index_capacity;
            let cap_mask = cap - 1;
            for (i, e) in entries.iter().enumerate() {
                if masks[i] != 0 {
                    continue;
                }
                let lh = e.identity.layout_hash;
                let mut pos = slot_for_layout_hash(lh, cap);
                let mut found = false;
                for _ in 0..cap {
                    let idx = slots[pos as usize];
                    if idx == MREG_INDEX_EMPTY {
                        break;
                    }
                    if idx == i as u32 && entries[idx as usize].identity.layout_hash == lh {
                        found = true;
                        break;
                    }
                    pos = (pos + 1) & cap_mask;
                }
                if !found {
                    return err("valid entry not locatable in index");
                }
            }
        }

        Ok(Self {
            raw: data.to_vec(),
            header: h,
            entries,
            slots,
            invalid_mask: masks,
            invalid_entry_count,
            bad_crc_entry_count,
        })
    }

    /// Reads a file from disk and validates it via [`Self::from_bytes`].
    pub fn from_file(path: &Path) -> Result<Self, RegistryError> {
        let meta = fs::metadata(path)
            .map_err(|e| RegistryError(format!("cannot open registry file: {e}")))?;
        if meta.len() > u64::from(u32::MAX) {
            return Err(RegistryError("registry file too large".to_string()));
        }
        let bytes = fs::read(path)
            .map_err(|e| RegistryError(format!("cannot read registry file: {e}")))?;
        Self::from_bytes(&bytes)
    }

    /// Builds a canonical `mesh_registry.bin` v1 byte buffer from entry specs.
    pub fn build_bytes(specs: &[RegistryEntrySpec]) -> Result<Vec<u8>, RegistryError> {
        let mut entries = Vec::with_capacity(specs.len());
        let mut blobs = Vec::new();
        let mut seen_hashes = HashSet::with_capacity(specs.len());

        for sp in specs {
            let mut e = sp.entry;
            if !seen_hashes.insert(e.identity.layout_hash) {
                return Err(RegistryError("duplicate layout_hash".to_string()));
            }
            if let Some(ref name) = sp.name {
                e.name_artifact.name_offset = blobs.len() as u32;
                e.name_artifact.name_length = name.len() as u32;
                blobs.extend_from_slice(name);
            } else if !sp.preserve_name_artifact {
                e.name_artifact.name_offset = MREG_NO_NAME;
                e.name_artifact.name_length = 0;
            }
            if sp.auto_crc {
                e.classify.entry_crc32 = compute_entry_crc(&e);
            }
            entries.push(e);
        }

        let count = entries.len() as u32;
        let capacity = if count > 0 {
            let min_cap = (2u64 * u64::from(count)).max(8);
            let mut cap = 8u64;
            while cap < min_cap {
                cap <<= 1;
            }
            cap as u32
        } else {
            0
        };

        let entries_off = u64::from(MREG_ENTRIES_OFFSET);
        let index_off = entries_off + u64::from(count) * u64::from(MREG_ENTRY_SIZE);
        let index_end = index_off + u64::from(capacity) * 4;
        let blobs_off = if blobs.is_empty() { 0 } else { index_end };
        let blobs_size = blobs.len() as u64;
        let data_end = if blobs.is_empty() {
            index_end
        } else {
            index_end + blobs_size
        };
        let total = (data_end + 7) & !7;
        if total > u64::from(u32::MAX) {
            return Err(RegistryError("registry too large".to_string()));
        }

        let mut slots = vec![MREG_INDEX_EMPTY; capacity as usize];
        if capacity != 0 {
            let mask = capacity - 1;
            for (i, e) in entries.iter().enumerate() {
                let mut pos = slot_for_layout_hash(e.identity.layout_hash, capacity);
                while slots[pos as usize] != MREG_INDEX_EMPTY {
                    pos = (pos + 1) & mask;
                }
                slots[pos as usize] = i as u32;
            }
        }

        let mut flags = MregHeaderFlags::CRC32_VALID;
        if count > 0 {
            flags |= MregHeaderFlags::INDEX_PRESENT;
        }
        if !blobs.is_empty() {
            flags |= MregHeaderFlags::BLOBS_PRESENT;
        }

        let header = MregHeader {
            magic: MREG_MAGIC,
            version: MREG_VERSION,
            header_size: MREG_HEADER_SIZE,
            flags,
            entry_count: count,
            entry_size: MREG_ENTRY_SIZE,
            entries_offset: entries_off as u32,
            index_offset: index_off as u32,
            index_capacity: capacity,
            blobs_offset: blobs_off as u32,
            blobs_size: blobs_size as u32,
            total_size: total as u32,
            crc32: 0,
            reserved: [0, 0],
        };

        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&header.to_le_bytes());
        for e in &entries {
            out.extend_from_slice(&e.to_le_bytes());
        }
        for s in &slots {
            out.extend_from_slice(&s.to_le_bytes());
        }
        if !blobs.is_empty() {
            out.extend_from_slice(&blobs);
        }
        out.resize(total as usize, 0);
        let crc = compute_file_crc(&out);
        out[HEADER_CRC_OFFSET..HEADER_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    #[inline]
    pub fn header(&self) -> &MregHeader {
        &self.header
    }

    #[inline]
    pub fn entry_count(&self) -> u32 {
        self.entries.len() as u32
    }

    /// Raw entry by index (even if its CRC or domain is invalid).
    #[inline]
    pub fn entry_at(&self, index: u32) -> Option<&MregEntry> {
        self.entries.get(index as usize)
    }

    /// `true` iff the entry passes CRC and closed-domain validation.
    #[inline]
    pub fn entry_valid(&self, index: u32) -> bool {
        self.invalid_mask
            .get(index as usize)
            .is_some_and(|&m| m == 0)
    }

    #[inline]
    pub fn entry_invalid_mask(&self, index: u32) -> u32 {
        self.invalid_mask.get(index as usize).copied().unwrap_or(0)
    }

    #[inline]
    pub fn invalid_entry_count(&self) -> u32 {
        self.invalid_entry_count
    }

    #[inline]
    pub fn bad_crc_entry_count(&self) -> u32 {
        self.bad_crc_entry_count
    }

    /// O(1) open-addressing lookup by `layout_hash`. Ignores invalid entries.
    pub fn find_by_layout_hash(&self, layout_hash: u64) -> Option<&MregEntry> {
        let cap = self.header.index_capacity;
        if self.slots.is_empty() || cap == 0 {
            return None;
        }
        let mask = cap - 1;
        let mut pos = slot_for_layout_hash(layout_hash, cap);
        for _ in 0..cap {
            let idx = self.slots[pos as usize];
            if idx == MREG_INDEX_EMPTY {
                return None;
            }
            if let Some(entry) = self.entries.get(idx as usize) {
                if entry.identity.layout_hash == layout_hash {
                    return if self.invalid_mask[idx as usize] == 0 {
                        Some(entry)
                    } else {
                        None
                    };
                }
            }
            pos = (pos + 1) & mask;
        }
        None
    }

    /// O(1) lookup by `layout_hash` verified against `root_sig_hash`.
    pub fn find_by_layout_and_root_sig(
        &self,
        layout_hash: u64,
        root_sig_hash: u64,
    ) -> Option<&MregEntry> {
        self.find_by_layout_hash(layout_hash)
            .filter(|e| e.identity.root_sig_hash == root_sig_hash)
    }

    /// UTF-8 name of `entry` (no NUL terminator), or `None` if absent/invalid.
    pub fn name_of(&self, entry: &MregEntry) -> Option<&str> {
        let na = &entry.name_artifact;
        if na.name_offset == MREG_NO_NAME {
            return None;
        }
        let blobs_size = u64::from(self.header.blobs_size);
        let name_off = u64::from(na.name_offset);
        let name_len = u64::from(na.name_length);
        if name_off > blobs_size || name_off + name_len > blobs_size {
            return None;
        }
        let abs = u64::from(self.header.blobs_offset) + name_off;
        let raw_len = self.raw.len() as u64;
        if abs > raw_len || name_len > raw_len - abs {
            return None;
        }
        core::str::from_utf8(&self.raw[abs as usize..(abs + name_len) as usize]).ok()
    }

    /// O(1) lookup + effective routing decision matching `RegistryTable::Resolve`.
    pub fn resolve(&self, layout_hash: u64) -> Resolution<'_> {
        let cap = self.header.index_capacity;
        if self.slots.is_empty() || cap == 0 {
            return Resolution::default();
        }
        let mask = cap - 1;
        let mut pos = slot_for_layout_hash(layout_hash, cap);
        for _ in 0..cap {
            let idx = self.slots[pos as usize];
            if idx == MREG_INDEX_EMPTY {
                break;
            }
            if let Some(entry) = self.entries.get(idx as usize) {
                if entry.identity.layout_hash == layout_hash {
                    let inv = self.invalid_mask[idx as usize];
                    let mut r = Resolution {
                        entry_index: idx,
                        flags: entry.classify.flags,
                        input_classification: MregClassification::from_u32(
                            entry.classify.classification,
                        )
                        .unwrap_or(MregClassification::Unknown),
                        ..Resolution::default()
                    };
                    if inv != 0 {
                        r.found = false;
                        r.entry = None;
                        r.entry_invalid_mask = inv;
                        r.effective_classification = MregClassification::FullComputeFallback;
                        r.fallback_required = true;
                        r.use_fast_path = false;
                        r.rejected = false;
                        r.reason_mask = 0;
                        if (inv & EntryInvalidBits::CRC) != 0 {
                            r.reason_mask |= ResolveReasonBits::ENTRY_INVALID_CRC;
                            r.reason = "entry_invalid_crc";
                        }
                        if (inv & !EntryInvalidBits::CRC) != 0 {
                            r.reason_mask |= ResolveReasonBits::ENTRY_INVALID_DOMAIN;
                            if r.reason_mask == ResolveReasonBits::ENTRY_INVALID_DOMAIN {
                                r.reason = "entry_invalid_domain";
                            }
                        }
                        return r;
                    }
                    r.found = true;
                    r.entry = Some(entry);
                    return decide_valid_entry(r, entry);
                }
            }
            pos = (pos + 1) & mask;
        }
        Resolution::default()
    }
}

fn entry_domain_invalid_mask(e: &MregEntry) -> u32 {
    let mut m = 0u32;
    let g = &e.geometry;
    let c = &e.classify;
    let l = &e.limits;

    if g.output_topology != MregOutputTopology::Triangle as u16 {
        m |= EntryInvalidBits::OUTPUT_TOPOLOGY;
    }
    if g.index_size != 2 && g.index_size != 4 {
        m |= EntryInvalidBits::INDEX_SIZE;
    }
    if g.unique_vertex_index_size != 2 && g.unique_vertex_index_size != 4 {
        m |= EntryInvalidBits::UVI_SIZE;
    }
    if (g.vertex_attribute_mask & !VERTEX_ATTR_KNOWN_MASK) != 0 {
        m |= EntryInvalidBits::VERTEX_ATTR_MASK;
    }
    if g.numthreads_x == 0 || g.numthreads_y == 0 || g.numthreads_z == 0 {
        m |= EntryInvalidBits::NUM_THREADS;
    }
    if g.shader_max_verts < 1
        || g.shader_max_verts > 256
        || g.shader_max_prims < 1
        || g.shader_max_prims > 256
    {
        m |= EntryInvalidBits::SHADER_MAX;
    }

    let mut bbox_ok = true;
    for i in 0..3 {
        let mn = l.bbox_min[i];
        let mx = l.bbox_max[i];
        if !mn.is_finite() || !mx.is_finite() || mn > mx {
            bbox_ok = false;
        }
    }
    if !bbox_ok {
        m |= EntryInvalidBits::BBOX;
    }

    if !l.sphere_center.iter().all(|v| v.is_finite()) {
        m |= EntryInvalidBits::SPHERE_CENTER;
    }
    if !l.sphere_radius.is_finite() || l.sphere_radius < 0.0 {
        m |= EntryInvalidBits::SPHERE_RADIUS;
    }

    if c.classification > MregClassification::Rejected as u32 {
        m |= EntryInvalidBits::CLASSIFICATION;
    }
    if (c.flags & !KNOWN_FLAGS_MASK) != 0 {
        m |= EntryInvalidBits::FLAGS;
    }
    if e.name_artifact.name_offset == MREG_NO_NAME && e.name_artifact.name_length != 0 {
        m |= EntryInvalidBits::NAME;
    }

    m
}

fn reason_for_mask(mask: u32) -> &'static str {
    if (mask & ResolveReasonBits::UNKNOWN_FLAGS) != 0 {
        "unknown_flags"
    } else if (mask & ResolveReasonBits::FALLBACK_FLAGS) != 0 {
        "fallback_flags"
    } else if (mask & ResolveReasonBits::PSO_CREATE_FAILED) != 0 {
        "pso_create_failed"
    } else if (mask & ResolveReasonBits::MESH_GROUP_ID_ZERO) != 0 {
        "mesh_group_id_zero"
    } else if (mask & ResolveReasonBits::OUTPUT_TOPOLOGY) != 0 {
        "output_topology"
    } else if (mask & ResolveReasonBits::INVALID_HASHES) != 0 {
        "invalid_hashes"
    } else if (mask & ResolveReasonBits::ARTIFACT_MISSING) != 0 {
        "artifact_missing"
    } else if (mask & ResolveReasonBits::CONVERT_ABI_MISMATCH) != 0 {
        "convert_abi_mismatch"
    } else if (mask & ResolveReasonBits::AS_PRESENT) != 0 {
        "as_present"
    } else if (mask & ResolveReasonBits::ENTRY_INVALID_CRC) != 0 {
        "entry_invalid_crc"
    } else if (mask & ResolveReasonBits::ENTRY_INVALID_DOMAIN) != 0 {
        "entry_invalid_domain"
    } else if (mask & ResolveReasonBits::CLASSIFICATION_UNKNOWN) != 0 {
        "classification_unknown"
    } else if (mask & ResolveReasonBits::CLASSIFICATION_INVALID) != 0 {
        "classification_invalid"
    } else if (mask & ResolveReasonBits::REJECTED) != 0 {
        "rejected"
    } else if (mask & ResolveReasonBits::NOT_FOUND) != 0 {
        "not_found"
    } else {
        "ok"
    }
}

fn decide_valid_entry<'a>(mut r: Resolution<'a>, e: &'a MregEntry) -> Resolution<'a> {
    let cls = e.classify.classification;
    r.input_classification =
        MregClassification::from_u32(cls).unwrap_or(MregClassification::Unknown);
    r.flags = e.classify.flags;

    if cls == MregClassification::Rejected as u32 {
        r.effective_classification = MregClassification::Rejected;
        r.rejected = true;
        r.fallback_required = true;
        r.use_fast_path = false;
        r.reason_mask = ResolveReasonBits::REJECTED;
        r.reason = "rejected";
        return r;
    }
    if cls == MregClassification::Unknown as u32 {
        r.effective_classification = MregClassification::FullComputeFallback;
        r.fallback_required = true;
        r.use_fast_path = false;
        r.reason_mask = ResolveReasonBits::CLASSIFICATION_UNKNOWN;
        r.reason = "classification_unknown";
        return r;
    }
    if cls == MregClassification::FullComputeFallback as u32 {
        r.effective_classification = MregClassification::FullComputeFallback;
        r.fallback_required = true;
        r.use_fast_path = false;
        r.reason_mask = ResolveReasonBits::NONE;
        r.reason = "full_compute_fallback";
        return r;
    }

    // STATIC_FAST_PATH: safe only if every check passes.
    let mut reasons = 0u32;
    let flags = e.classify.flags;
    if (flags & !KNOWN_FLAGS_MASK) != 0 {
        reasons |= ResolveReasonBits::UNKNOWN_FLAGS;
    }
    if (flags & FALLBACK_REQUIRED_MASK) != 0 {
        reasons |= ResolveReasonBits::FALLBACK_FLAGS;
    }
    if (flags & MregFlags::PSO_CREATE_FAILED) != 0 {
        reasons |= ResolveReasonBits::PSO_CREATE_FAILED;
    }
    if e.identity.mesh_group_id == 0 {
        reasons |= ResolveReasonBits::MESH_GROUP_ID_ZERO;
    }
    if e.geometry.output_topology != MregOutputTopology::Triangle as u16 {
        reasons |= ResolveReasonBits::OUTPUT_TOPOLOGY;
    }
    if e.identity.dxil_ms_hash == 0 || e.identity.root_sig_hash == 0 {
        reasons |= ResolveReasonBits::INVALID_HASHES;
    }
    if e.name_artifact.artifact_crc32 == 0 {
        reasons |= ResolveReasonBits::ARTIFACT_MISSING;
    }
    if e.classify.convert_abi != CONVERT_ABI_CURRENT {
        reasons |= ResolveReasonBits::CONVERT_ABI_MISMATCH;
    }
    if e.identity.dxil_as_hash != 0 {
        reasons |= ResolveReasonBits::AS_PRESENT;
    }

    if reasons != 0 {
        r.effective_classification = MregClassification::FullComputeFallback;
        r.fallback_required = true;
        r.use_fast_path = false;
        r.reason_mask = reasons;
        r.reason = reason_for_mask(reasons);
        return r;
    }

    r.effective_classification = MregClassification::StaticFastPath;
    r.fallback_required = false;
    r.use_fast_path = true;
    r.reason_mask = ResolveReasonBits::NONE;
    r.reason = "fast_path";
    r
}

#[inline]
fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

#[inline]
fn read_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

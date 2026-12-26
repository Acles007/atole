//! Pure emulation logic (zero D3D12/DXC/Windows dependencies).
//!
//! Direct port of `refs/mesh-hybrid-cpp/src/proxy/emu_logic.{h,cpp}`:
//! - O(1) dispatch pattern key (`hash_dispatch_pattern`, `make_dispatch_key`)
//! - FAST / AUTO-FAST / FALLBACK validation (`validate_*`)
//! - Variant selection (`choose_variant`, `choose_variant_for_pso`)
//! - Chunking (`compute_chunk_dims`), upload ring slot reservation tokens
//! - Command signature parsing & validation up to 64 arguments

use std::sync::atomic::{AtomicI32, Ordering};

use mh_abi::mix64;
use mh_abi::registry::{
    is_fallback_required, MregClassification, MregOutputTopology, CONVERT_ABI_CURRENT,
    KNOWN_FLAGS_MASK,
};
use mh_dxil::meta::{
    KNOWN_VARIANT_FLAGS_MASK, K_DRAW_ARGS_OFFSET, K_DRAW_ARGS_REGION_BYTES,
    K_INDIRECT_DRAW_ARG_STRIDE, K_MAX_FAST_GROUPS, K_META_HEADER_SIZE, K_META_MAGIC,
    K_META_VERSION, K_SCRATCH_CAP, K_TRASH_OFFSET, K_TRASH_REGION_BYTES,
    VARIANT_FLAG_AMPLIFICATION, VARIANT_FLAG_AVAILABLE, VARIANT_FLAG_COMPACTED,
    VARIANT_FLAG_INDEX_ONLY, VARIANT_FLAG_INDEX_R16, VARIANT_FLAG_NAN_FREE_FAST,
    VARIANT_FLAG_NAN_SANITIZED, VARIANT_FLAG_PACKED_ATTR, VARIANT_FLAG_REJECTED,
};

#[inline]
fn fold(h: u64, v: u64) -> u64 {
    mix64(h ^ mix64(v.wrapping_add(0x9E37_79B9_7F4A_7C15)))
}

// ---------------------------------------------------------------------------
// O(1) dispatch key
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchArgPattern {
    pub index: u32,
    /// `1`=CBV, `2`=SRV, `3`=UAV, `4`=Table, `5`=Consts
    pub kind: u32,
    pub value: u64,
    pub size: u32,
    pub const_hash: u64,
}

impl DispatchArgPattern {
    pub const KIND_CBV: u32 = 1;
    pub const KIND_SRV: u32 = 2;
    pub const KIND_UAV: u32 = 3;
    pub const KIND_TABLE: u32 = 4;
    pub const KIND_CONSTS: u32 = 5;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchVbPattern {
    pub slot: u32,
    pub location: u64,
    pub size: u32,
    pub stride: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchPattern {
    pub args: Vec<DispatchArgPattern>,
    pub has_ib: bool,
    pub ib_location: u64,
    pub ib_size: u32,
    pub ib_format: u32,
    pub vbs: Vec<DispatchVbPattern>,
}

pub fn hash_dispatch_pattern(p: &DispatchPattern) -> u64 {
    let mut h = 0x4D48_5031_5545_0000u64;
    h = fold(h, p.args.len() as u64);
    for a in &p.args {
        h = fold(h, u64::from(a.index));
        h = fold(h, u64::from(a.kind));
        h = fold(h, a.value);
        h = fold(h, u64::from(a.size));
        h = fold(h, a.const_hash);
    }
    h = fold(h, u64::from(p.has_ib));
    h = fold(h, p.ib_location);
    h = fold(h, u64::from(p.ib_size));
    h = fold(h, u64::from(p.ib_format));
    h = fold(h, p.vbs.len() as u64);
    for v in &p.vbs {
        h = fold(h, u64::from(v.slot));
        h = fold(h, v.location);
        h = fold(h, u64::from(v.size));
        h = fold(h, u64::from(v.stride));
    }
    h
}

pub fn make_dispatch_key(root_sig_hash: u64, pso_ms_hash: u64, p: &DispatchPattern) -> u64 {
    mix64(root_sig_hash ^ pso_ms_hash ^ hash_dispatch_pattern(p))
}

// ---------------------------------------------------------------------------
// FAST / AUTO-FAST / FALLBACK validation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastReject {
    None,
    ResolveNotFound,
    ResolveNotFastPath,
    ResolveRejected,
    ClassificationNotFast,
    AsPresent,
    ConvertAbiMismatch,
    EntryConvertAbiMismatch,
    OutputTopologyNotTriangle,
    ArtifactMissing,
    ArtifactCrcMismatch,
    ConvertNotOk,
    MetaAbiMismatch,
    MetaLayoutHashMismatch,
    FastNotAvailable,
    FastNotIndexOnly,
    MetaVertsMismatch,
    MetaVertexBytesMismatch,
    MetaNumThreadsMismatch,
    EntryVertsMismatch,
    EntryPrimsMismatch,
    EntryNumThreadsMismatch,
    EntryOutputTopologyMismatch,
    HashesMismatch,
    ParsedMetaMismatch,
    VariantSizeMismatch,
    FlagsFallbackRequired,
    FastIndexSizeInvalid,
    FastIndexR16Mismatch,
    FastCompactedInvalid,
    FastLayoutMismatch,
    MetaOffsetsMismatch,
    FallbackIndexSizeInvalid,
    FallbackFlagsInvalid,
    NanFreeFastNotTrusted,
    AutoFastNanSanitizedMissing,
}

impl FastReject {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "ok",
            Self::ResolveNotFound => "resolve_not_found",
            Self::ResolveNotFastPath => "resolve_not_fast_path",
            Self::ResolveRejected => "resolve_rejected",
            Self::ClassificationNotFast => "classification_not_fast",
            Self::AsPresent => "as_present",
            Self::ConvertAbiMismatch => "convert_abi_mismatch",
            Self::EntryConvertAbiMismatch => "entry_convert_abi_mismatch",
            Self::OutputTopologyNotTriangle => "output_topology",
            Self::ArtifactMissing => "artifact_missing",
            Self::ArtifactCrcMismatch => "artifact_crc_mismatch",
            Self::ConvertNotOk => "convert_not_ok",
            Self::MetaAbiMismatch => "meta_abi_mismatch",
            Self::MetaLayoutHashMismatch => "meta_layout_hash_mismatch",
            Self::FastNotAvailable => "fast_not_available",
            Self::FastNotIndexOnly => "fast_not_index_only",
            Self::MetaVertsMismatch => "meta_verts_mismatch",
            Self::MetaVertexBytesMismatch => "meta_vertex_bytes_mismatch",
            Self::MetaNumThreadsMismatch => "meta_numthreads_mismatch",
            Self::EntryVertsMismatch => "entry_verts_mismatch",
            Self::EntryPrimsMismatch => "entry_prims_mismatch",
            Self::EntryNumThreadsMismatch => "entry_numthreads_mismatch",
            Self::EntryOutputTopologyMismatch => "entry_output_topology_mismatch",
            Self::HashesMismatch => "hashes_mismatch",
            Self::ParsedMetaMismatch => "parsed_meta_mismatch",
            Self::VariantSizeMismatch => "variant_size_mismatch",
            Self::FlagsFallbackRequired => "flags_fallback_required",
            Self::FastIndexSizeInvalid => "fast_index_size_invalid",
            Self::FastIndexR16Mismatch => "fast_index_r16_mismatch",
            Self::FastCompactedInvalid => "fast_compacted_invalid",
            Self::FastLayoutMismatch => "fast_layout_mismatch",
            Self::MetaOffsetsMismatch => "meta_offsets_mismatch",
            Self::FallbackIndexSizeInvalid => "fallback_index_size_invalid",
            Self::FallbackFlagsInvalid => "fallback_flags_invalid",
            Self::NanFreeFastNotTrusted => "nan_free_fast_not_trusted",
            Self::AutoFastNanSanitizedMissing => "auto_fast_nan_sanitized_missing",
        }
    }
}

#[derive(Clone, Debug)]
pub struct FastCheckInput {
    pub resolve_found: bool,
    pub resolve_use_fast_path: bool,
    pub resolve_rejected: bool,
    pub resolve_effective_classification: u32,
    pub entry_present: bool,

    pub entry_classification: u32,
    pub entry_flags: u32,
    pub entry_convert_abi: u32,
    pub entry_mesh_group_id: u64,
    pub entry_layout_hash: u64,
    pub entry_ms_hash: u64,
    pub entry_ps_hash: u64,
    pub entry_as_hash: u64,
    pub entry_root_sig_hash: u64,
    pub entry_vertex_stride: u32,
    pub entry_artifact_crc32: u32,
    pub entry_max_verts: u16,
    pub entry_max_prims: u16,
    pub entry_num_threads_x: u16,
    pub entry_num_threads_y: u16,
    pub entry_num_threads_z: u16,
    pub entry_output_topology: u16,

    pub convert_ok: bool,
    pub stream_has_as: bool,
    pub convert_abi_current: u32,
    pub convert_abi: u32,
    pub computed_layout_hash: u64,
    pub computed_ms_hash: u64,
    pub computed_ps_hash: u64,
    pub computed_as_hash: u64,
    pub computed_root_sig_hash: u64,
    pub meta_parsed: bool,
    pub parsed_num_threads_x: u32,
    pub parsed_num_threads_y: u32,
    pub parsed_num_threads_z: u32,
    pub parsed_max_verts: u32,
    pub parsed_max_prims: u32,
    pub parsed_output_topology: u32,

    pub meta_magic: u32,
    pub meta_version: u16,
    pub meta_header_size: u16,
    pub meta_convert_abi: u32,
    pub meta_layout_hash: u64,
    pub meta_bundle_crc32: u32,
    pub artifact_crc32: u32,
    pub fast_available: bool,
    pub fast_index_only: bool,
    pub fast_max_verts: u32,
    pub fast_max_prims: u32,
    pub fast_vertex_bytes: u32,
    pub fast_max_groups: u32,
    pub fast_idx_region: u32,
    pub fast_num_threads_x: u16,
    pub fast_num_threads_y: u16,
    pub fast_num_threads_z: u16,
    pub fast_cs_size: u32,
    pub fast_vs_size: u32,
    pub actual_cs_size: u32,
    pub actual_vs_size: u32,
    pub fast_index_size: u16,
    pub fast_index_r16: bool,
    pub fast_compacted: bool,
    pub fast_draw_args_offset: u32,
    pub fast_trash_offset: u32,
    pub fast_flags: u32,
    pub fast_nan_free_fast: bool,
    pub fast_nan_sanitized: bool,
    pub trust_asset_finite: bool,
}

impl Default for FastCheckInput {
    fn default() -> Self {
        Self {
            resolve_found: false,
            resolve_use_fast_path: false,
            resolve_rejected: false,
            resolve_effective_classification: 0,
            entry_present: false,
            entry_classification: 0,
            entry_flags: 0,
            entry_convert_abi: 0,
            entry_mesh_group_id: 0,
            entry_layout_hash: 0,
            entry_ms_hash: 0,
            entry_ps_hash: 0,
            entry_as_hash: 0,
            entry_root_sig_hash: 0,
            entry_vertex_stride: 0,
            entry_artifact_crc32: 0,
            entry_max_verts: 0,
            entry_max_prims: 0,
            entry_num_threads_x: 0,
            entry_num_threads_y: 0,
            entry_num_threads_z: 0,
            entry_output_topology: 0,
            convert_ok: false,
            stream_has_as: false,
            convert_abi_current: CONVERT_ABI_CURRENT,
            convert_abi: CONVERT_ABI_CURRENT,
            computed_layout_hash: 0,
            computed_ms_hash: 0,
            computed_ps_hash: 0,
            computed_as_hash: 0,
            computed_root_sig_hash: 0,
            meta_parsed: false,
            parsed_num_threads_x: 0,
            parsed_num_threads_y: 0,
            parsed_num_threads_z: 0,
            parsed_max_verts: 0,
            parsed_max_prims: 0,
            parsed_output_topology: 0,
            meta_magic: K_META_MAGIC,
            meta_version: K_META_VERSION,
            meta_header_size: K_META_HEADER_SIZE as u16,
            meta_convert_abi: CONVERT_ABI_CURRENT,
            meta_layout_hash: 0,
            meta_bundle_crc32: 0,
            artifact_crc32: 0,
            fast_available: false,
            fast_index_only: false,
            fast_max_verts: 0,
            fast_max_prims: 0,
            fast_vertex_bytes: 0,
            fast_max_groups: 0,
            fast_idx_region: 0,
            fast_num_threads_x: 0,
            fast_num_threads_y: 0,
            fast_num_threads_z: 0,
            fast_cs_size: 0,
            fast_vs_size: 0,
            actual_cs_size: 0,
            actual_vs_size: 0,
            fast_index_size: 4,
            fast_index_r16: false,
            fast_compacted: false,
            fast_draw_args_offset: K_DRAW_ARGS_OFFSET,
            fast_trash_offset: K_TRASH_OFFSET,
            fast_flags: 0,
            fast_nan_free_fast: false,
            fast_nan_sanitized: false,
            trust_asset_finite: false,
        }
    }
}

pub fn auto_fast_policy_from_env(value: Option<&str>) -> bool {
    match value {
        None | Some("") => true,
        Some("0") => false,
        Some(_) => true,
    }
}

/// Tier-0 direct pull-VS execution policy (`MESH_HYBRID_TIER0`).
/// `Auto` is the default and prefers FAST; Tier-0 only runs with `Force`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier0Mode {
    Auto,
    Off,
    Force,
}

/// Parses `MESH_HYBRID_TIER0`: absent/empty/`auto` -> `Auto`,
/// `off|0|false` -> `Off`, `force|on|1` -> `Force`.
pub fn tier0_mode_from_env(value: Option<&str>) -> Tier0Mode {
    let Some(raw) = value else {
        return Tier0Mode::Auto;
    };
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") {
        Tier0Mode::Auto
    } else if t.eq_ignore_ascii_case("off") || t == "0" || t.eq_ignore_ascii_case("false") {
        Tier0Mode::Off
    } else if t.eq_ignore_ascii_case("force") || t.eq_ignore_ascii_case("on") || t == "1" {
        Tier0Mode::Force
    } else {
        Tier0Mode::Auto
    }
}

/// Parses `MESH_HYBRID_PACKED_ATTR` (Tier-1 fallback packed-attribute contract).
/// Absent/empty/`auto`/`on`/`1` -> enabled; `off`/`0`/`false` -> disabled.
pub fn packed_attr_enabled_from_env(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                true
            } else {
                !(t.eq_ignore_ascii_case("off")
                    || t == "0"
                    || t.eq_ignore_ascii_case("false"))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// In-flight submission pacing (`MESH_HYBRID_MAX_INFLIGHT`)
// ---------------------------------------------------------------------------

/// Conservative default maximum number of active (fence-uncompleted) emulated
/// mesh-hybrid submissions before a new one waits for the oldest fence slot.
pub const DEFAULT_MAX_INFLIGHT_SUBMISSIONS: u32 = 12;
/// Hard upper bound accepted from the environment / test override.
pub const MAX_MAX_INFLIGHT_SUBMISSIONS: u32 = 256;

/// Parses `MESH_HYBRID_MAX_INFLIGHT`:
/// - absent / empty / whitespace -> default 12;
/// - `0` / `off` / `false` -> `0` (pacing disabled);
/// - integer in `1..=256` -> that value;
/// - anything else (negative, >256, non-numeric) -> default 12.
pub fn max_inflight_from_env(value: Option<&str>) -> u32 {
    let Some(raw) = value else {
        return DEFAULT_MAX_INFLIGHT_SUBMISSIONS;
    };
    let t = raw.trim();
    if t.is_empty() {
        return DEFAULT_MAX_INFLIGHT_SUBMISSIONS;
    }
    if t == "0" || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("false") {
        return 0;
    }
    match t.parse::<u32>() {
        Ok(n) if (1..=MAX_MAX_INFLIGHT_SUBMISSIONS).contains(&n) => n,
        _ => DEFAULT_MAX_INFLIGHT_SUBMISSIONS,
    }
}

static MAX_INFLIGHT_OVERRIDE: AtomicI32 = AtomicI32::new(-1);

/// Test/diagnostic override (`None` = env/default; `Some(n)` clamps to 256).
pub fn set_max_inflight_override(value: Option<u32>) {
    let stored = match value {
        None => -1,
        Some(n) => n.min(MAX_MAX_INFLIGHT_SUBMISSIONS) as i32,
    };
    MAX_INFLIGHT_OVERRIDE.store(stored, Ordering::Release);
}

/// Effective in-flight submission cap (override > env > default 12).
pub fn max_inflight_submissions() -> u32 {
    let ov = MAX_INFLIGHT_OVERRIDE.load(Ordering::Acquire);
    if ov >= 0 {
        return ov as u32;
    }
    static ENV: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| {
        let val = std::env::var("MESH_HYBRID_MAX_INFLIGHT").ok();
        max_inflight_from_env(val.as_deref())
    })
}

/// Pure pacing decision: `fence_next` is the last assigned fence value
/// (values `1..=N`), `completed = GetCompletedValue()`. When
/// `fence_next - completed >= max_inflight`, returns the fence value to wait
/// for (`fence_next - max_inflight + 1`); otherwise `None` (zero-wait cost).
/// `max_inflight == 0` disables pacing; `completed >= fence_next` means nothing
/// is in flight. Arithmetic is saturating (no underflow / wraparound panic).
#[inline]
pub const fn inflight_wait_target(
    fence_next: u64,
    completed: u64,
    max_inflight: u32,
) -> Option<u64> {
    if max_inflight == 0 || fence_next == 0 || completed >= fence_next {
        return None;
    }
    let cap = max_inflight as u64;
    if fence_next.saturating_sub(completed) < cap {
        return None;
    }
    Some(fence_next.saturating_sub(cap).saturating_add(1))
}

#[allow(clippy::too_many_arguments)]
fn check_fast_layout(
    fast_max_verts: u32,
    fast_max_prims: u32,
    fast_index_size: u16,
    fast_max_groups: u32,
    fast_idx_region: u32,
    fast_compacted: bool,
    fast_index_r16: bool,
    fast_available: bool,
    fast_index_only: bool,
) -> FastReject {
    let cap = u64::from(K_SCRATCH_CAP);
    let idx_bytes = if fast_compacted || fast_index_r16 {
        u64::from(fast_max_prims) * 3 * u64::from(fast_index_size)
    } else {
        u64::from(fast_max_prims) * 12
    };
    if idx_bytes == 0 {
        return FastReject::FastLayoutMismatch;
    }
    let groups = u64::from(fast_max_groups);
    if groups > cap / idx_bytes {
        return FastReject::FastLayoutMismatch;
    }
    if fast_compacted || fast_index_r16 {
        if !fast_available || !fast_index_only {
            return FastReject::FastCompactedInvalid;
        }
        let mut limit = u64::from(K_MAX_FAST_GROUPS);
        if fast_index_size == 2 {
            if fast_max_verts == 0 || fast_max_verts > 65_536 {
                return FastReject::FastLayoutMismatch;
            }
            let r16_limit = 65_536u64 / u64::from(fast_max_verts);
            if r16_limit < limit {
                limit = r16_limit;
            }
        }
        let mut expected_groups = cap / idx_bytes;
        if expected_groups > limit {
            expected_groups = limit;
        }
        if expected_groups == 0 || groups != expected_groups {
            return FastReject::FastLayoutMismatch;
        }
        let expected_region = (expected_groups * idx_bytes + 255) & !255;
        if expected_region > cap || u64::from(fast_idx_region) != expected_region {
            return FastReject::FastLayoutMismatch;
        }
    } else {
        let raw_bytes = groups * idx_bytes;
        if raw_bytes > cap || u64::from(fast_idx_region) < raw_bytes || u64::from(fast_idx_region) > cap {
            return FastReject::FastLayoutMismatch;
        }
    }
    FastReject::None
}

pub fn validate_fast_variant(i: &FastCheckInput) -> FastReject {
    let k_fast_class = MregClassification::StaticFastPath as u32;
    let k_rejected_class = MregClassification::Rejected as u32;
    let k_tri = MregOutputTopology::Triangle as u16;

    if !i.resolve_found || !i.entry_present {
        return FastReject::ResolveNotFound;
    }
    if i.resolve_rejected {
        return FastReject::ResolveRejected;
    }
    if !i.resolve_use_fast_path || i.resolve_effective_classification != k_fast_class {
        return FastReject::ResolveNotFastPath;
    }
    if i.entry_classification == k_rejected_class {
        return FastReject::ResolveRejected;
    }
    if i.entry_classification != k_fast_class {
        return FastReject::ClassificationNotFast;
    }
    if i.entry_mesh_group_id == 0 {
        return FastReject::ResolveNotFastPath;
    }
    if (i.entry_flags & !KNOWN_FLAGS_MASK) != 0 || is_fallback_required(i.entry_flags) {
        return FastReject::FlagsFallbackRequired;
    }
    if (i.fast_nan_free_fast || (i.fast_flags & VARIANT_FLAG_NAN_FREE_FAST) != 0) && !i.trust_asset_finite {
        return FastReject::NanFreeFastNotTrusted;
    }
    if (i.fast_flags & VARIANT_FLAG_PACKED_ATTR) != 0 {
        return FastReject::FlagsFallbackRequired;
    }
    if i.stream_has_as || i.entry_as_hash != 0 || i.computed_as_hash != 0 {
        return FastReject::AsPresent;
    }
    if i.entry_convert_abi != i.convert_abi_current {
        return FastReject::EntryConvertAbiMismatch;
    }
    if i.convert_abi != i.convert_abi_current || i.meta_convert_abi != i.convert_abi_current {
        return FastReject::ConvertAbiMismatch;
    }
    if i.entry_output_topology != k_tri {
        return FastReject::OutputTopologyNotTriangle;
    }
    if i.entry_artifact_crc32 == 0 {
        return FastReject::ArtifactMissing;
    }
    if !i.convert_ok {
        return FastReject::ConvertNotOk;
    }
    if i.artifact_crc32 == 0
        || i.meta_bundle_crc32 == 0
        || i.artifact_crc32 != i.entry_artifact_crc32
        || i.meta_bundle_crc32 != i.entry_artifact_crc32
    {
        return FastReject::ArtifactCrcMismatch;
    }
    if i.meta_magic != K_META_MAGIC
        || i.meta_version != K_META_VERSION
        || i.meta_header_size != K_META_HEADER_SIZE as u16
    {
        return FastReject::MetaAbiMismatch;
    }
    if i.meta_layout_hash != i.computed_layout_hash || i.entry_layout_hash != i.computed_layout_hash {
        return FastReject::MetaLayoutHashMismatch;
    }
    if !i.fast_available {
        return FastReject::FastNotAvailable;
    }
    if !i.fast_index_only {
        return FastReject::FastNotIndexOnly;
    }
    if i.fast_index_size != 2 && i.fast_index_size != 4 {
        return FastReject::FastIndexSizeInvalid;
    }
    if i.fast_index_r16 {
        if i.fast_index_size != 2 {
            return FastReject::FastIndexR16Mismatch;
        }
    } else if i.fast_index_size != 4 {
        return FastReject::FastIndexR16Mismatch;
    }
    if i.actual_cs_size == 0
        || i.actual_vs_size == 0
        || i.actual_cs_size != i.fast_cs_size
        || i.actual_vs_size != i.fast_vs_size
    {
        return FastReject::VariantSizeMismatch;
    }
    if i.fast_max_verts != u32::from(i.entry_max_verts) {
        return FastReject::EntryVertsMismatch;
    }
    if i.fast_max_prims != u32::from(i.entry_max_prims) {
        return FastReject::EntryPrimsMismatch;
    }
    if i.fast_vertex_bytes != 0 || i.entry_vertex_stride != 0 {
        return FastReject::MetaVertexBytesMismatch;
    }
    if i.entry_ms_hash != i.computed_ms_hash
        || i.entry_ps_hash != i.computed_ps_hash
        || i.entry_as_hash != i.computed_as_hash
        || i.entry_root_sig_hash != i.computed_root_sig_hash
    {
        return FastReject::HashesMismatch;
    }
    if i.meta_parsed {
        if i.parsed_max_verts != i.fast_max_verts || i.parsed_max_prims != i.fast_max_prims {
            return FastReject::ParsedMetaMismatch;
        }
        if i.parsed_num_threads_x != u32::from(i.fast_num_threads_x)
            || i.parsed_num_threads_y != u32::from(i.fast_num_threads_y)
            || i.parsed_num_threads_z != u32::from(i.fast_num_threads_z)
        {
            return FastReject::ParsedMetaMismatch;
        }
        if i.parsed_output_topology != u32::from(k_tri) {
            return FastReject::ParsedMetaMismatch;
        }
        if u32::from(i.entry_num_threads_x) != i.parsed_num_threads_x
            || u32::from(i.entry_num_threads_y) != i.parsed_num_threads_y
            || u32::from(i.entry_num_threads_z) != i.parsed_num_threads_z
        {
            return FastReject::EntryNumThreadsMismatch;
        }
        if u32::from(i.entry_max_verts) != i.parsed_max_verts
            || u32::from(i.entry_max_prims) != i.parsed_max_prims
        {
            return FastReject::ParsedMetaMismatch;
        }
        if u32::from(i.entry_output_topology) != i.parsed_output_topology {
            return FastReject::EntryOutputTopologyMismatch;
        }
    }
    if i.fast_max_verts == 0
        || i.fast_max_verts > 256
        || i.fast_max_prims == 0
        || i.fast_max_prims > 256
        || i.fast_max_groups == 0
        || i.fast_idx_region > K_SCRATCH_CAP
    {
        return FastReject::MetaVertsMismatch;
    }
    if i.fast_draw_args_offset != K_DRAW_ARGS_OFFSET || i.fast_trash_offset != K_TRASH_OFFSET {
        return FastReject::MetaOffsetsMismatch;
    }
    check_fast_layout(
        i.fast_max_verts,
        i.fast_max_prims,
        i.fast_index_size,
        i.fast_max_groups,
        i.fast_idx_region,
        i.fast_compacted,
        i.fast_index_r16,
        i.fast_available,
        i.fast_index_only,
    )
}

pub fn validate_auto_fast_variant(i: &FastCheckInput) -> FastReject {
    let k_tri = u32::from(MregOutputTopology::Triangle as u16);
    if i.stream_has_as || i.computed_as_hash != 0 {
        return FastReject::AsPresent;
    }
    if !i.convert_ok {
        return FastReject::ConvertNotOk;
    }
    if i.convert_abi_current != CONVERT_ABI_CURRENT
        || i.convert_abi != i.convert_abi_current
        || i.meta_convert_abi != i.convert_abi_current
    {
        return FastReject::ConvertAbiMismatch;
    }
    if i.meta_magic != K_META_MAGIC
        || i.meta_version != K_META_VERSION
        || i.meta_header_size != K_META_HEADER_SIZE as u16
    {
        return FastReject::MetaAbiMismatch;
    }
    if i.computed_layout_hash == 0 || i.meta_layout_hash != i.computed_layout_hash {
        return FastReject::MetaLayoutHashMismatch;
    }
    if i.computed_ms_hash == 0 || i.computed_root_sig_hash == 0 {
        return FastReject::HashesMismatch;
    }
    if !i.meta_parsed {
        return FastReject::ParsedMetaMismatch;
    }
    if i.parsed_output_topology != k_tri {
        return FastReject::OutputTopologyNotTriangle;
    }
    if i.artifact_crc32 == 0 || i.meta_bundle_crc32 == 0 {
        return FastReject::ArtifactMissing;
    }
    if i.artifact_crc32 != i.meta_bundle_crc32 {
        return FastReject::ArtifactCrcMismatch;
    }
    if i.fast_nan_free_fast || (i.fast_flags & VARIANT_FLAG_NAN_FREE_FAST) != 0 {
        return FastReject::NanFreeFastNotTrusted;
    }
    if (i.fast_flags & !KNOWN_VARIANT_FLAGS_MASK) != 0
        || (i.fast_flags
            & (VARIANT_FLAG_REJECTED | VARIANT_FLAG_AMPLIFICATION | VARIANT_FLAG_PACKED_ATTR))
            != 0
    {
        return FastReject::FlagsFallbackRequired;
    }
    let nan_sanitized = i.fast_nan_sanitized || (i.fast_flags & VARIANT_FLAG_NAN_SANITIZED) != 0;
    if !nan_sanitized {
        return FastReject::AutoFastNanSanitizedMissing;
    }
    if !i.fast_available {
        return FastReject::FastNotAvailable;
    }
    if !i.fast_index_only {
        return FastReject::FastNotIndexOnly;
    }
    if i.fast_flags != 0 {
        if ((i.fast_flags & VARIANT_FLAG_AVAILABLE) != 0) != i.fast_available
            || ((i.fast_flags & VARIANT_FLAG_INDEX_ONLY) != 0) != i.fast_index_only
        {
            return FastReject::FlagsFallbackRequired;
        }
        if ((i.fast_flags & VARIANT_FLAG_COMPACTED) != 0) != i.fast_compacted {
            return FastReject::FastCompactedInvalid;
        }
        if ((i.fast_flags & VARIANT_FLAG_INDEX_R16) != 0) != i.fast_index_r16 {
            return FastReject::FastIndexR16Mismatch;
        }
    }
    if i.fast_vertex_bytes != 0 {
        return FastReject::MetaVertexBytesMismatch;
    }
    if i.parsed_max_verts != i.fast_max_verts || i.parsed_max_prims != i.fast_max_prims {
        return FastReject::ParsedMetaMismatch;
    }
    if i.fast_num_threads_x == 0
        || i.fast_num_threads_y == 0
        || i.fast_num_threads_z == 0
        || i.parsed_num_threads_x != u32::from(i.fast_num_threads_x)
        || i.parsed_num_threads_y != u32::from(i.fast_num_threads_y)
        || i.parsed_num_threads_z != u32::from(i.fast_num_threads_z)
    {
        return FastReject::MetaNumThreadsMismatch;
    }
    if i.fast_max_verts == 0 || i.fast_max_verts > 256 || i.fast_max_prims == 0 || i.fast_max_prims > 256
    {
        return FastReject::MetaVertsMismatch;
    }
    if i.actual_cs_size == 0
        || i.actual_vs_size == 0
        || i.actual_cs_size != i.fast_cs_size
        || i.actual_vs_size != i.fast_vs_size
    {
        return FastReject::VariantSizeMismatch;
    }
    if i.fast_index_size != 2 && i.fast_index_size != 4 {
        return FastReject::FastIndexSizeInvalid;
    }
    if i.fast_index_r16 {
        if i.fast_index_size != 2 {
            return FastReject::FastIndexR16Mismatch;
        }
    } else if i.fast_index_size != 4 {
        return FastReject::FastIndexR16Mismatch;
    }
    if i.fast_draw_args_offset != K_DRAW_ARGS_OFFSET || i.fast_trash_offset != K_TRASH_OFFSET {
        return FastReject::MetaOffsetsMismatch;
    }
    check_fast_layout(
        i.fast_max_verts,
        i.fast_max_prims,
        i.fast_index_size,
        i.fast_max_groups,
        i.fast_idx_region,
        i.fast_compacted,
        i.fast_index_r16,
        i.fast_available,
        i.fast_index_only,
    )
}

#[derive(Clone, Debug)]
pub struct FallbackCheckInput {
    pub convert_ok: bool,
    pub meta_magic: u32,
    pub meta_version: u16,
    pub meta_header_size: u16,
    pub meta_convert_abi: u32,
    pub convert_abi_current: u32,
    pub meta_layout_hash: u64,
    pub computed_layout_hash: u64,
    pub fallback_available: bool,
    pub fallback_max_verts: u32,
    pub fallback_max_prims: u32,
    pub fallback_vertex_bytes: u32,
    pub fallback_max_groups: u32,
    pub fallback_idx_region: u32,
    pub fallback_num_threads_x: u16,
    pub fallback_num_threads_y: u16,
    pub fallback_num_threads_z: u16,
    pub fallback_cs_size: u32,
    pub fallback_vs_size: u32,
    pub actual_cs_size: u32,
    pub actual_vs_size: u32,
    pub meta_parsed: bool,
    pub parsed_max_verts: u32,
    pub parsed_max_prims: u32,
    pub parsed_num_threads_x: u32,
    pub parsed_num_threads_y: u32,
    pub parsed_num_threads_z: u32,
    pub parsed_output_topology: u32,
    pub entry_vertex_stride: u32,
    pub scratch_cap: u32,
    pub fallback_index_size: u16,
    pub fallback_index_r16: bool,
    pub fallback_compacted: bool,
    pub fallback_flags: u32,
    pub fallback_draw_args_offset: u32,
    pub fallback_trash_offset: u32,
}

impl Default for FallbackCheckInput {
    fn default() -> Self {
        Self {
            convert_ok: false,
            meta_magic: K_META_MAGIC,
            meta_version: K_META_VERSION,
            meta_header_size: K_META_HEADER_SIZE as u16,
            meta_convert_abi: CONVERT_ABI_CURRENT,
            convert_abi_current: CONVERT_ABI_CURRENT,
            meta_layout_hash: 0,
            computed_layout_hash: 0,
            fallback_available: false,
            fallback_max_verts: 0,
            fallback_max_prims: 0,
            fallback_vertex_bytes: 0,
            fallback_max_groups: 0,
            fallback_idx_region: 0,
            fallback_num_threads_x: 0,
            fallback_num_threads_y: 0,
            fallback_num_threads_z: 0,
            fallback_cs_size: 0,
            fallback_vs_size: 0,
            actual_cs_size: 0,
            actual_vs_size: 0,
            meta_parsed: false,
            parsed_max_verts: 0,
            parsed_max_prims: 0,
            parsed_num_threads_x: 0,
            parsed_num_threads_y: 0,
            parsed_num_threads_z: 0,
            parsed_output_topology: 0,
            entry_vertex_stride: 0,
            scratch_cap: K_SCRATCH_CAP,
            fallback_index_size: 4,
            fallback_index_r16: false,
            fallback_compacted: false,
            fallback_flags: 0x5,
            fallback_draw_args_offset: K_DRAW_ARGS_OFFSET,
            fallback_trash_offset: K_TRASH_OFFSET,
        }
    }
}

pub fn validate_fallback_variant(i: &FallbackCheckInput) -> FastReject {
    const K_LINE_TOPO: u32 = 2;
    const K_TRI_TOPO: u32 = 3;
    if !i.convert_ok {
        return FastReject::ConvertNotOk;
    }
    if i.meta_magic != K_META_MAGIC
        || i.meta_version != K_META_VERSION
        || i.meta_header_size != K_META_HEADER_SIZE as u16
    {
        return FastReject::MetaAbiMismatch;
    }
    if i.meta_convert_abi != i.convert_abi_current {
        return FastReject::ConvertAbiMismatch;
    }
    if i.meta_layout_hash != i.computed_layout_hash {
        return FastReject::MetaLayoutHashMismatch;
    }
    if !i.fallback_available {
        return FastReject::FastNotAvailable;
    }
    if (i.fallback_flags & 0x5) != 0x5 || (i.fallback_flags & !0x21D) != 0 {
        return FastReject::FallbackFlagsInvalid;
    }
    if i.actual_cs_size == 0
        || i.actual_vs_size == 0
        || i.actual_cs_size != i.fallback_cs_size
        || i.actual_vs_size != i.fallback_vs_size
    {
        return FastReject::VariantSizeMismatch;
    }
    if i.fallback_max_verts == 0
        || i.fallback_max_verts > 256
        || i.fallback_max_prims == 0
        || i.fallback_max_prims > 256
        || i.fallback_max_groups == 0
    {
        return FastReject::MetaVertsMismatch;
    }
    if i.fallback_num_threads_x == 0 || i.fallback_num_threads_y == 0 || i.fallback_num_threads_z == 0 {
        return FastReject::MetaNumThreadsMismatch;
    }
    if i.fallback_index_size != 4 {
        return FastReject::FallbackIndexSizeInvalid;
    }
    if i.fallback_index_r16 || i.fallback_compacted {
        return FastReject::FallbackFlagsInvalid;
    }
    if i.fallback_draw_args_offset != K_DRAW_ARGS_OFFSET
        || i.fallback_trash_offset != K_TRASH_OFFSET
    {
        return FastReject::MetaOffsetsMismatch;
    }
    if i.fallback_vertex_bytes < 4
        || i.fallback_vertex_bytes > 4096
        || (i.fallback_vertex_bytes & 3) != 0
    {
        return FastReject::MetaVertsMismatch;
    }
    if i.entry_vertex_stride != 0 && i.entry_vertex_stride != i.fallback_vertex_bytes {
        return FastReject::MetaVertexBytesMismatch;
    }
    let cap = u64::from(i.scratch_cap);
    let idx_region = u64::from(i.fallback_idx_region);
    if idx_region > cap {
        return FastReject::MetaVertsMismatch;
    }
    let idx_per_prim = if i.meta_parsed && i.parsed_output_topology == K_LINE_TOPO {
        8u64
    } else {
        12u64
    };
    let idx_per_group = u64::from(i.fallback_max_prims) * idx_per_prim;
    if idx_per_group == 0 || u64::from(i.fallback_max_groups) > idx_region / idx_per_group {
        return FastReject::MetaVertsMismatch;
    }
    let vtx_per_group = u64::from(i.fallback_max_verts) * u64::from(i.fallback_vertex_bytes);
    if vtx_per_group == 0 || u64::from(i.fallback_max_groups) > (cap - idx_region) / vtx_per_group {
        return FastReject::MetaVertsMismatch;
    }
    if i.meta_parsed {
        if i.parsed_max_verts != i.fallback_max_verts || i.parsed_max_prims != i.fallback_max_prims {
            return FastReject::ParsedMetaMismatch;
        }
        if i.parsed_num_threads_x != u32::from(i.fallback_num_threads_x)
            || i.parsed_num_threads_y != u32::from(i.fallback_num_threads_y)
            || i.parsed_num_threads_z != u32::from(i.fallback_num_threads_z)
        {
            return FastReject::MetaNumThreadsMismatch;
        }
        if i.parsed_output_topology != K_TRI_TOPO && i.parsed_output_topology != K_LINE_TOPO {
            return FastReject::ParsedMetaMismatch;
        }
    }
    FastReject::None
}

// ---------------------------------------------------------------------------
// Variant choice & chunking
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariantChoice {
    None,
    Fast,
    Fallback,
}

pub const fn choose_variant(
    valid_group_match: bool,
    fast_validated_and_ready: bool,
    fallback_ready: bool,
) -> VariantChoice {
    if valid_group_match && fast_validated_and_ready {
        VariantChoice::Fast
    } else if fallback_ready {
        VariantChoice::Fallback
    } else {
        VariantChoice::None
    }
}

pub const fn choose_variant_for_pso(
    valid_group_match: bool,
    index_evidence: bool,
    index_mismatch: bool,
    auto_fast: bool,
    fast_validated_and_ready: bool,
    fallback_ready: bool,
) -> VariantChoice {
    let evidence_ok = if auto_fast {
        !index_mismatch
    } else {
        index_evidence && !index_mismatch
    };
    choose_variant(
        valid_group_match && evidence_ok,
        fast_validated_and_ready,
        fallback_ready,
    )
}

pub fn compute_chunk_dims(x: u32, y: u32, z: u32, max_groups: u32) -> (u32, u32, u32) {
    if max_groups == 0 {
        return (0, 0, 0);
    }
    let total = u64::from(x) * u64::from(y) * u64::from(z);
    if total <= u64::from(max_groups) {
        return (x, y, z);
    }
    let xy = u64::from(x) * u64::from(y);
    if xy <= u64::from(max_groups) && xy > 0 {
        let cz = (u64::from(max_groups) / xy).max(1) as u32;
        (x, y, cz)
    } else if u64::from(x) <= u64::from(max_groups) && x > 0 {
        let cy = (u64::from(max_groups) / u64::from(x)).max(1) as u32;
        (x, cy, 1)
    } else {
        (max_groups, 1, 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadChunkBudget {
    pub accepted: u32,
    pub truncated: bool,
}

pub const fn limit_chunks_to_upload_slots(
    requested_chunks: u64,
    free_slots: u32,
) -> UploadChunkBudget {
    if requested_chunks > free_slots as u64 {
        UploadChunkBudget {
            accepted: free_slots,
            truncated: true,
        }
    } else {
        UploadChunkBudget {
            accepted: requested_chunks as u32,
            truncated: false,
        }
    }
}

pub const fn valid_bytecode_length(len: u64) -> bool {
    len > 0 && len <= (64 << 20)
}

// ---------------------------------------------------------------------------
// Upload ring slot tokens (ownerGen)
// ---------------------------------------------------------------------------

pub const UPLOAD_SLOT_RESERVED: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadSlotRef {
    pub slot: u32,
    pub reserva_id: u64,
}

pub fn next_upload_reservation_id(counter: &mut u64) -> u64 {
    *counter = counter.wrapping_add(1);
    if *counter == 0 || *counter == UPLOAD_SLOT_RESERVED {
        *counter = 1;
    }
    *counter
}

pub const fn upload_slot_free_for_reserve(pending: u64, completed: u64) -> bool {
    if pending == 0 {
        true
    } else if pending == UPLOAD_SLOT_RESERVED {
        false
    } else {
        pending <= completed
    }
}

/// Lowest submitted upload-slot fence value that has not completed yet.
/// `None` when every slot is free or only unsubmitted reservations remain
/// (waiting on the GPU fence cannot make progress in that case).
pub fn min_inflight_upload_fence(slot_pending: &[u64], completed: u64) -> Option<u64> {
    slot_pending
        .iter()
        .copied()
        .filter(|&p| p != 0 && p != UPLOAD_SLOT_RESERVED && p > completed)
        .min()
}

/// `true` when any upload slot is reserved by an unsubmitted recording.
pub fn upload_ring_has_reserved(slot_pending: &[u64]) -> bool {
    slot_pending.contains(&UPLOAD_SLOT_RESERVED)
}

pub fn reserve_upload_slot(
    slot: u32,
    reserva_id: u64,
    pending: &mut [u64],
    owner_reserva_id: &mut [u64],
) {
    let idx = slot as usize;
    if idx >= pending.len() || reserva_id == 0 {
        return;
    }
    pending[idx] = UPLOAD_SLOT_RESERVED;
    if idx < owner_reserva_id.len() {
        owner_reserva_id[idx] = reserva_id;
    }
}

pub fn assign_upload_slot_execution(
    slot: u32,
    reserva_id: u64,
    signal_value: u64,
    pending: &mut [u64],
    owner_reserva_id: &[u64],
) -> bool {
    let idx = slot as usize;
    if idx >= pending.len()
        || reserva_id == 0
        || signal_value == 0
        || signal_value == UPLOAD_SLOT_RESERVED
    {
        return false;
    }
    if pending[idx] != UPLOAD_SLOT_RESERVED {
        return false;
    }
    if idx >= owner_reserva_id.len() || owner_reserva_id[idx] != reserva_id {
        return false;
    }
    pending[idx] = signal_value;
    true
}

pub fn release_reserved_upload_slot(
    slot: u32,
    reserva_id: u64,
    pending: &mut [u64],
    owner_reserva_id: &mut [u64],
) -> bool {
    let idx = slot as usize;
    if idx >= pending.len() || reserva_id == 0 {
        return false;
    }
    if pending[idx] != UPLOAD_SLOT_RESERVED {
        return false;
    }
    if idx >= owner_reserva_id.len() || owner_reserva_id[idx] != reserva_id {
        return false;
    }
    pending[idx] = 0;
    owner_reserva_id[idx] = 0;
    true
}

/// Splits a global upload slot index into `(block_idx, local_slot)` for
/// fixed-size ring blocks of `slots_per_block` slots.
#[inline]
pub const fn upload_slot_block_local(slot: u32, slots_per_block: u32) -> (u32, u32) {
    if slots_per_block == 0 {
        return (0, 0);
    }
    (slot / slots_per_block, slot % slots_per_block)
}

/// Circular scan over the existing `slot_pending` slots of a (possibly
/// multi-block) upload ring, reserving up to `want` free slots. `cursor` is
/// updated to the slot after the last examined position. `completed` is the
/// device fence completed value used to recycle submitted slots. Returns how
/// many slots were reserved (appended to reservation state + caller's
/// `accepted_refs`). Pure so ring wrap/growth/release logic is unit-testable.
pub fn reserve_upload_ring_existing(
    slot_pending: &mut [u64],
    slot_reserva_id: &mut [u64],
    cursor: &mut u32,
    reserva_counter: &mut u64,
    want: u64,
    completed: u64,
    accepted_refs: &mut Vec<UploadSlotRef>,
) -> u64 {
    let total = slot_pending.len() as u32;
    if total == 0 || want == 0 {
        return 0;
    }
    let start = (*cursor) % total;
    let mut idx = start;
    let mut accepted = 0u64;
    for _ in 0..total {
        if accepted >= want {
            break;
        }
        let slot_idx = idx;
        idx = (slot_idx + 1) % total;
        let pending = slot_pending[slot_idx as usize];
        if pending != 0 && !upload_slot_free_for_reserve(pending, completed) {
            continue;
        }
        let rid = next_upload_reservation_id(reserva_counter);
        reserve_upload_slot(slot_idx, rid, slot_pending, slot_reserva_id);
        accepted_refs.push(UploadSlotRef {
            slot: slot_idx,
            reserva_id: rid,
        });
        *cursor = (slot_idx + 1) % total;
        accepted += 1;
    }
    accepted
}

/// Plans how many new upload-ring blocks are needed to satisfy `want` total
/// reservations when `already_accepted` slots are already available, capped by
/// `max_blocks`. Returns `(new_blocks_to_create, final_accepted)`.
/// Pure: does not touch GPU resources.
pub fn plan_upload_growth(
    current_blocks: usize,
    slots_per_block: u32,
    max_blocks: usize,
    already_accepted: u64,
    want: u64,
) -> (usize, u64) {
    if already_accepted >= want || slots_per_block == 0 {
        return (0, already_accepted);
    }
    if current_blocks >= max_blocks {
        return (0, already_accepted);
    }
    let remaining = want - already_accepted;
    let cap_blocks = max_blocks - current_blocks;
    let slots_u64 = u64::from(slots_per_block);
    let needed = remaining.div_ceil(slots_u64);
    let new_blocks = if needed > cap_blocks as u64 {
        cap_blocks
    } else {
        needed as usize
    };
    let added_slots = (new_blocks as u64).saturating_mul(slots_u64);
    let accepted = already_accepted.saturating_add(remaining.min(added_slots));
    (new_blocks, accepted)
}

/// `true` when a failed PSO variant creation should be negative-cached for the
/// device: only deterministic `E_INVALIDARG` failures. Transient/device-loss
/// errors (`DXGI_ERROR_DEVICE_REMOVED`/`HUNG`, `E_OUTOFMEMORY`, ...) are never
/// cached so recovery/retry remains possible.
#[inline]
pub const fn is_cacheable_pso_failure_hr(hr: i32) -> bool {
    (hr as u32) == 0x8007_0057 // E_INVALIDARG
}

/// Composite key for the per-device negative PSO variant failure cache:
/// `(layout_hash, stage, aux_hash)`.
#[inline]
pub const fn pso_failure_key(layout_hash: u64, stage: u32, aux_hash: u64) -> (u64, u8, u64) {
    (layout_hash, stage as u8, aux_hash)
}

// ---------------------------------------------------------------------------
// Command signature parsing & validation (up to 64 arguments)
// ---------------------------------------------------------------------------

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndirectArgType {
    Draw = 0,
    DrawIndexed = 1,
    Dispatch = 2,
    VertexBufferView = 3,
    IndexBufferView = 4,
    RootConstant = 5,
    ConstantBufferView = 6,
    ShaderResourceView = 7,
    UnorderedAccessView = 8,
    DispatchRays = 9,
    DispatchMesh = 10,
    IncrementingConstant = 11,
}

impl IndirectArgType {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Draw),
            1 => Some(Self::DrawIndexed),
            2 => Some(Self::Dispatch),
            3 => Some(Self::VertexBufferView),
            4 => Some(Self::IndexBufferView),
            5 => Some(Self::RootConstant),
            6 => Some(Self::ConstantBufferView),
            7 => Some(Self::ShaderResourceView),
            8 => Some(Self::UnorderedAccessView),
            9 => Some(Self::DispatchRays),
            10 => Some(Self::DispatchMesh),
            11 => Some(Self::IncrementingConstant),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndirectArgDescInput {
    pub typ: u32,
    pub root_param_index: u32,
    pub dest_offset_dwords: u32,
    pub num_dwords: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndirectPrefixArg {
    pub typ: u32,
    pub offset: u32,
    pub size: u32,
    pub root_param_index: u32,
    pub dest_offset_dwords: u32,
    pub num_dwords: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandSignatureLayout {
    pub supported: bool,
    pub reason: &'static str,
    pub byte_stride: u32,
    pub num_args: u32,
    pub mesh_arg_index: u32,
    pub mesh_offset: u32,
    pub prefix_bytes: u32,
    pub total_arg_bytes: u32,
    pub simple: bool,
    pub has_prefix_args: bool,
    pub prefix_args: Vec<IndirectPrefixArg>,
}

fn reject_sig(byte_stride: u32, num_args: u32, reason: &'static str) -> CommandSignatureLayout {
    CommandSignatureLayout {
        supported: false,
        reason,
        byte_stride,
        num_args,
        ..CommandSignatureLayout::default()
    }
}

pub fn analyze_command_signature(
    args: &[IndirectArgDescInput],
    byte_stride: u32,
) -> CommandSignatureLayout {
    let num_args = args.len() as u32;
    if args.is_empty() {
        return reject_sig(byte_stride, num_args, "no_arguments");
    }
    if byte_stride == 0 {
        return reject_sig(byte_stride, num_args, "stride_zero");
    }
    if (byte_stride & 3) != 0 {
        return reject_sig(byte_stride, num_args, "stride_not_multiple_of_4");
    }
    if args.len() > 64 {
        return reject_sig(byte_stride, num_args, "too_many_arguments");
    }

    let mut mesh_count = 0u32;
    let mut mesh_index = 0u32;
    for (i, a) in args.iter().enumerate() {
        if a.typ == IndirectArgType::DispatchMesh as u32 {
            mesh_count += 1;
            mesh_index = i as u32;
        }
    }
    if mesh_count == 0 {
        return reject_sig(byte_stride, num_args, "no_dispatch_mesh");
    }
    if mesh_count > 1 {
        return reject_sig(byte_stride, num_args, "multiple_dispatch_mesh");
    }
    if mesh_index + 1 != num_args {
        return reject_sig(byte_stride, num_args, "args_after_dispatch_mesh");
    }

    let mut prefix_args = Vec::with_capacity(mesh_index as usize);
    let mut offset = 0u32;
    for a in &args[..mesh_index as usize] {
        let mut p = IndirectPrefixArg {
            typ: a.typ,
            offset,
            size: 0,
            root_param_index: a.root_param_index,
            dest_offset_dwords: 0,
            num_dwords: 0,
        };
        match IndirectArgType::from_u32(a.typ) {
            Some(IndirectArgType::RootConstant) => {
                if a.num_dwords == 0 || a.num_dwords > 64 {
                    return reject_sig(byte_stride, num_args, "root_constant_invalid");
                }
                if a.dest_offset_dwords >= 64 || a.dest_offset_dwords > 64 - a.num_dwords {
                    return reject_sig(byte_stride, num_args, "root_constant_range");
                }
                p.dest_offset_dwords = a.dest_offset_dwords;
                p.num_dwords = a.num_dwords;
                p.size = a.num_dwords * 4;
            }
            Some(
                IndirectArgType::ConstantBufferView
                | IndirectArgType::ShaderResourceView
                | IndirectArgType::UnorderedAccessView,
            ) => {
                p.size = 8;
            }
            Some(IndirectArgType::VertexBufferView) => {
                return reject_sig(byte_stride, num_args, "vertex_buffer_view_unsupported");
            }
            Some(IndirectArgType::IndexBufferView) => {
                return reject_sig(byte_stride, num_args, "index_buffer_view_unsupported");
            }
            Some(IndirectArgType::Draw) => {
                return reject_sig(byte_stride, num_args, "draw_prefix_unsupported");
            }
            Some(IndirectArgType::DrawIndexed) => {
                return reject_sig(byte_stride, num_args, "draw_indexed_prefix_unsupported");
            }
            Some(IndirectArgType::Dispatch) => {
                return reject_sig(byte_stride, num_args, "dispatch_prefix_unsupported");
            }
            Some(IndirectArgType::DispatchRays) => {
                return reject_sig(byte_stride, num_args, "dispatch_rays_unsupported");
            }
            Some(IndirectArgType::IncrementingConstant) => {
                return reject_sig(byte_stride, num_args, "incrementing_constant_unsupported");
            }
            Some(IndirectArgType::DispatchMesh) => {
                return reject_sig(byte_stride, num_args, "multiple_dispatch_mesh");
            }
            None => {
                return reject_sig(byte_stride, num_args, "unknown_arg_type_unsupported");
            }
        }
        let Some(next) = offset.checked_add(p.size) else {
            return reject_sig(byte_stride, num_args, "offsets_overflow");
        };
        if next > byte_stride {
            return reject_sig(byte_stride, num_args, "stride_too_small");
        }
        offset = next;
        prefix_args.push(p);
    }

    let Some(total_arg_bytes) = offset.checked_add(12) else {
        return reject_sig(byte_stride, num_args, "offsets_overflow");
    };
    if total_arg_bytes > byte_stride {
        return reject_sig(byte_stride, num_args, "stride_too_small");
    }

    let has_prefix_args = !prefix_args.is_empty();
    let simple = mesh_index == 0 && offset == 0 && total_arg_bytes == 12 && byte_stride == 12;
    CommandSignatureLayout {
        supported: true,
        reason: "ok",
        byte_stride,
        num_args,
        mesh_arg_index: mesh_index,
        mesh_offset: offset,
        prefix_bytes: offset,
        total_arg_bytes,
        simple,
        has_prefix_args,
        prefix_args,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RootParamSigInfo {
    pub typ: u32,
    pub num_dwords: u32,
}

pub fn validate_prefix_args_against_root_params(
    layout: &CommandSignatureLayout,
    params: &[RootParamSigInfo],
) -> &'static str {
    for p in &layout.prefix_args {
        let idx = p.root_param_index as usize;
        if idx >= params.len() {
            return "root_param_out_of_range";
        }
        let rp = params[idx];
        match IndirectArgType::from_u32(p.typ) {
            Some(IndirectArgType::RootConstant) => {
                if rp.typ != 1 {
                    return "root_constant_param_mismatch";
                }
                if p.dest_offset_dwords > rp.num_dwords
                    || p.num_dwords > rp.num_dwords - p.dest_offset_dwords
                {
                    return "root_constant_range";
                }
            }
            Some(IndirectArgType::ConstantBufferView) => {
                if rp.typ != 2 {
                    return "cbv_param_mismatch";
                }
            }
            Some(IndirectArgType::ShaderResourceView) => {
                if rp.typ != 3 {
                    return "srv_param_mismatch";
                }
            }
            Some(IndirectArgType::UnorderedAccessView) => {
                if rp.typ != 4 {
                    return "uav_param_mismatch";
                }
            }
            _ => return "unsupported_prefix_kind",
        }
    }
    "ok"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndirectBatchRange {
    pub ok: bool,
    pub reason: &'static str,
    pub total_bytes: u64,
}

pub fn compute_indirect_batch_range(
    args_offset: u64,
    max_command_count: u32,
    byte_stride: u32,
    buffer_bytes: u64,
) -> IndirectBatchRange {
    if max_command_count == 0 {
        return IndirectBatchRange {
            ok: true,
            reason: "ok",
            total_bytes: 0,
        };
    }
    if byte_stride == 0 {
        return IndirectBatchRange {
            ok: false,
            reason: "stride_zero",
            total_bytes: 0,
        };
    }
    let Some(span) = u64::from(max_command_count).checked_mul(u64::from(byte_stride)) else {
        return IndirectBatchRange {
            ok: false,
            reason: "args_range_overflow",
            total_bytes: 0,
        };
    };
    let Some(end) = args_offset.checked_add(span) else {
        return IndirectBatchRange {
            ok: false,
            reason: "args_range_overflow",
            total_bytes: 0,
        };
    };
    if end > buffer_bytes {
        return IndirectBatchRange {
            ok: false,
            reason: "args_out_of_range",
            total_bytes: 0,
        };
    }
    IndirectBatchRange {
        ok: true,
        reason: "ok",
        total_bytes: span,
    }
}

pub fn count_prep_chunk_groups(
    remaining_commands: u32,
    threads_per_group: u32,
    max_groups_per_dispatch: u32,
) -> u32 {
    if remaining_commands == 0 || threads_per_group == 0 || max_groups_per_dispatch == 0 {
        return 0;
    }
    let groups = u64::from(remaining_commands).div_ceil(u64::from(threads_per_group));
    groups.min(u64::from(max_groups_per_dispatch)) as u32
}

pub fn indirect_norm_range(max_command_count: u32, byte_stride: u32, capacity: u64) -> Option<u64> {
    if byte_stride == 0 {
        return None;
    }
    if max_command_count == 0 {
        return Some(0);
    }
    let bytes = u64::from(max_command_count).checked_mul(u64::from(byte_stride))?;
    if bytes > capacity {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_udiv_magic_exact_for_all_u16_dividends() {
        assert_eq!(pack_fast_udiv_magic(0), 0);
        assert_eq!(pack_fast_udiv_magic(65536), 0);
        for d in [
            1u32, 2, 3, 5, 7, 8, 9, 13, 14, 16, 27, 30, 31, 32, 63, 64, 65, 127, 128, 255, 256,
            1000, 3264, 4097, 32767, 32768, 32769, 65534, 65535,
        ] {
            let packed = pack_fast_udiv_magic(d);
            assert_ne!(packed, 0, "d={d}");
            let m = packed & 0xF_FFFF;
            let s = packed >> 20;
            for g in 0u32..=32767 {
                let q = g.wrapping_mul(m) >> s;
                let r = g - q * d;
                assert_eq!(q, g / d, "quotient mismatch for g={g} d={d}");
                assert_eq!(r, g % d, "remainder mismatch for g={g} d={d}");
            }
        }
    }

    #[test]
    fn command_signature_validates_17_64_and_65_args() {
        // 17 args (16 root constants + DISPATCH_MESH)
        let mut args17: Vec<IndirectArgDescInput> = (0..16)
            .map(|i| IndirectArgDescInput {
                typ: IndirectArgType::RootConstant as u32,
                root_param_index: i,
                dest_offset_dwords: 0,
                num_dwords: 1,
            })
            .collect();
        args17.push(IndirectArgDescInput {
            typ: IndirectArgType::DispatchMesh as u32,
            ..Default::default()
        });
        let l17 = analyze_command_signature(&args17, 16 * 4 + 12);
        assert!(l17.supported, "17 args should be supported: {}", l17.reason);
        assert_eq!(l17.prefix_args.len(), 16);
        assert_eq!(l17.mesh_offset, 64);

        // 64 args (63 root constants + DISPATCH_MESH)
        let mut args64: Vec<IndirectArgDescInput> = (0..63)
            .map(|i| IndirectArgDescInput {
                typ: IndirectArgType::RootConstant as u32,
                root_param_index: i,
                dest_offset_dwords: 0,
                num_dwords: 1,
            })
            .collect();
        args64.push(IndirectArgDescInput {
            typ: IndirectArgType::DispatchMesh as u32,
            ..Default::default()
        });
        let l64 = analyze_command_signature(&args64, 63 * 4 + 12);
        assert!(l64.supported, "64 args should be supported: {}", l64.reason);
        assert_eq!(l64.prefix_args.len(), 63);
        assert_eq!(l64.mesh_offset, 252);

        // 65 args (rejected)
        let mut args65 = args64;
        args65.insert(
            0,
            IndirectArgDescInput {
                typ: IndirectArgType::RootConstant as u32,
                root_param_index: 0,
                dest_offset_dwords: 0,
                num_dwords: 1,
            },
        );
        let l65 = analyze_command_signature(&args65, 64 * 4 + 12);
        assert!(!l65.supported);
        assert_eq!(l65.reason, "too_many_arguments");
    }

    #[test]
    fn command_signature_rejects_args_after_dispatch_mesh_and_bad_prefixes() {
        let args = [
            IndirectArgDescInput {
                typ: IndirectArgType::DispatchMesh as u32,
                ..Default::default()
            },
            IndirectArgDescInput {
                typ: IndirectArgType::RootConstant as u32,
                root_param_index: 0,
                dest_offset_dwords: 0,
                num_dwords: 1,
            },
        ];
        let l = analyze_command_signature(&args, 16);
        assert!(!l.supported);
        assert_eq!(l.reason, "args_after_dispatch_mesh");

        let cbv_args = [
            IndirectArgDescInput {
                typ: IndirectArgType::ConstantBufferView as u32,
                root_param_index: 1,
                ..Default::default()
            },
            IndirectArgDescInput {
                typ: IndirectArgType::DispatchMesh as u32,
                ..Default::default()
            },
        ];
        let lcbv = analyze_command_signature(&cbv_args, 20);
        assert!(lcbv.supported);
        let params_ok = [
            RootParamSigInfo { typ: 0, num_dwords: 0 },
            RootParamSigInfo { typ: 2, num_dwords: 0 },
        ];
        assert_eq!(validate_prefix_args_against_root_params(&lcbv, &params_ok), "ok");
        let params_bad = [
            RootParamSigInfo { typ: 0, num_dwords: 0 },
            RootParamSigInfo { typ: 3, num_dwords: 0 },
        ];
        assert_eq!(
            validate_prefix_args_against_root_params(&lcbv, &params_bad),
            "cbv_param_mismatch"
        );
    }

    #[test]
    fn indirect_batch_range_checks_overflow_and_bounds() {
        assert!(compute_indirect_batch_range(16, 4, 12, 64).ok);
        assert!(!compute_indirect_batch_range(16, 5, 12, 64).ok);
        assert_eq!(
            compute_indirect_batch_range(u64::MAX - 4, 1, 12, u64::MAX).reason,
            "args_range_overflow"
        );
    }

    #[test]
    fn variant_selection_handles_fast_auto_fast_and_fallback() {
        assert_eq!(
            choose_variant_for_pso(true, false, false, true, true, true),
            VariantChoice::Fast
        );
        assert_eq!(
            choose_variant_for_pso(true, false, false, false, true, true),
            VariantChoice::Fallback
        );
        assert_eq!(
            choose_variant_for_pso(true, true, true, true, true, true),
            VariantChoice::Fallback
        );
        assert_eq!(
            choose_variant_for_pso(true, true, false, false, false, true),
            VariantChoice::Fallback
        );
        assert_eq!(
            choose_variant_for_pso(false, false, false, false, false, false),
            VariantChoice::None
        );
        assert!(auto_fast_policy_from_env(None));
        assert!(auto_fast_policy_from_env(Some("")));
        assert!(auto_fast_policy_from_env(Some("1")));
        assert!(!auto_fast_policy_from_env(Some("0")));
    }

    #[test]
    fn validate_auto_fast_direct_and_compacted_and_nan_free_guard() {
        // max_verts=64, max_prims=126, R16 => idx_bytes=756, r16_limit=1024
        let idx_bytes = 126u64 * 3 * 2;
        let max_groups = 1024u32;
        let idx_region = ((u64::from(max_groups) * idx_bytes + 255) & !255) as u32;
        let base = FastCheckInput {
            convert_ok: true,
            computed_layout_hash: 0x1234,
            meta_layout_hash: 0x1234,
            computed_ms_hash: 0x5678,
            computed_root_sig_hash: 0x9ABC,
            meta_parsed: true,
            parsed_num_threads_x: 128,
            parsed_num_threads_y: 1,
            parsed_num_threads_z: 1,
            parsed_max_verts: 64,
            parsed_max_prims: 126,
            parsed_output_topology: 3,
            meta_bundle_crc32: 0xAABB_CCDD,
            artifact_crc32: 0xAABB_CCDD,
            fast_available: true,
            fast_index_only: true,
            fast_max_verts: 64,
            fast_max_prims: 126,
            fast_vertex_bytes: 0,
            fast_max_groups: max_groups,
            fast_idx_region: idx_region,
            fast_num_threads_x: 128,
            fast_num_threads_y: 1,
            fast_num_threads_z: 1,
            fast_cs_size: 1000,
            fast_vs_size: 500,
            actual_cs_size: 1000,
            actual_vs_size: 500,
            fast_index_size: 2,
            fast_index_r16: true,
            fast_compacted: false,
            fast_flags: VARIANT_FLAG_AVAILABLE
                | VARIANT_FLAG_INDEX_ONLY
                | VARIANT_FLAG_NAN_SANITIZED
                | VARIANT_FLAG_INDEX_R16,
            fast_nan_sanitized: true,
            ..Default::default()
        };
        assert_eq!(validate_auto_fast_variant(&base), FastReject::None);

        let mut compacted = base.clone();
        compacted.fast_compacted = true;
        compacted.fast_flags |= VARIANT_FLAG_COMPACTED;
        assert_eq!(validate_auto_fast_variant(&compacted), FastReject::None);

        let mut nan_free = base;
        nan_free.fast_nan_free_fast = true;
        nan_free.fast_flags |= VARIANT_FLAG_NAN_FREE_FAST;
        assert_eq!(
            validate_auto_fast_variant(&nan_free),
            FastReject::NanFreeFastNotTrusted
        );
    }

    #[test]
    fn validate_fallback_accepts_line_and_as_flags() {
        let fb = FallbackCheckInput {
            convert_ok: true,
            meta_layout_hash: 0x42,
            computed_layout_hash: 0x42,
            fallback_available: true,
            fallback_max_verts: 64,
            fallback_max_prims: 64,
            fallback_vertex_bytes: 32,
            fallback_max_groups: 16,
            fallback_idx_region: 16 * 64 * 8,
            fallback_num_threads_x: 64,
            fallback_num_threads_y: 1,
            fallback_num_threads_z: 1,
            fallback_cs_size: 2048,
            fallback_vs_size: 1024,
            actual_cs_size: 2048,
            actual_vs_size: 1024,
            meta_parsed: true,
            parsed_max_verts: 64,
            parsed_max_prims: 64,
            parsed_num_threads_x: 64,
            parsed_num_threads_y: 1,
            parsed_num_threads_z: 1,
            parsed_output_topology: 2, // LINE
            fallback_flags: VARIANT_FLAG_AVAILABLE
                | VARIANT_FLAG_NAN_SANITIZED
                | VARIANT_FLAG_AMPLIFICATION,
            ..Default::default()
        };
        assert_eq!(validate_fallback_variant(&fb), FastReject::None);
    }

    #[test]
    fn upload_slot_token_lifecycle() {
        let mut pending = vec![0u64; 4];
        let mut owner = vec![0u64; 4];
        let mut counter = 0u64;
        let r1 = next_upload_reservation_id(&mut counter);
        reserve_upload_slot(1, r1, &mut pending, &mut owner);
        assert!(!upload_slot_free_for_reserve(pending[1], 100));
        assert!(!release_reserved_upload_slot(1, r1 + 1, &mut pending, &mut owner));
        assert!(assign_upload_slot_execution(1, r1, 5, &mut pending, &owner));
        assert!(!upload_slot_free_for_reserve(pending[1], 4));
        assert!(upload_slot_free_for_reserve(pending[1], 5));
        let r2 = next_upload_reservation_id(&mut counter);
        reserve_upload_slot(1, r2, &mut pending, &mut owner);
        assert!(release_reserved_upload_slot(1, r2, &mut pending, &mut owner));
        assert_eq!(pending[1], 0);
    }

    #[test]
    fn upload_ring_wrap_reserves_and_releases_by_fence() {
        // 8-slot ring (two logical blocks of 4 slots in the flat arrays).
        let mut pending = vec![0u64; 8];
        let mut owner = vec![0u64; 8];
        let mut cursor = 0u32;
        let mut counter = 0u64;
        let mut refs = Vec::new();
        let n = reserve_upload_ring_existing(
            &mut pending,
            &mut owner,
            &mut cursor,
            &mut counter,
            6,
            0,
            &mut refs,
        );
        assert_eq!(n, 6);
        assert_eq!(refs.len(), 6);
        assert_eq!(refs[0].slot, 0);
        assert_eq!(refs[5].slot, 5);
        assert_eq!(cursor, 6);

        // Remaining 2 free slots (6,7) are found after wrap.
        let mut refs2 = Vec::new();
        let n2 = reserve_upload_ring_existing(
            &mut pending,
            &mut owner,
            &mut cursor,
            &mut counter,
            4,
            0,
            &mut refs2,
        );
        assert_eq!(n2, 2);
        assert_eq!(refs2[0].slot, 6);
        assert_eq!(refs2[1].slot, 7);

        // Assign fence 5 to the first six and check fence release semantics.
        for r in &refs {
            assert!(assign_upload_slot_execution(
                r.slot,
                r.reserva_id,
                5,
                &mut pending,
                &owner
            ));
        }
        let mut refs3 = Vec::new();
        assert_eq!(
            reserve_upload_ring_existing(
                &mut pending,
                &mut owner,
                &mut cursor,
                &mut counter,
                2,
                4,
                &mut refs3,
            ),
            0,
            "incomplete fence must not recycle slots"
        );
        // Slots 6/7 are still RESERVED (unsubmitted) so completed=5 only frees 0..5.
        assert_eq!(
            reserve_upload_ring_existing(
                &mut pending,
                &mut owner,
                &mut cursor,
                &mut counter,
                2,
                5,
                &mut refs3,
            ),
            2
        );
        assert_eq!(refs3[0].slot, 0);
        assert_eq!(refs3[1].slot, 1);
        // Unsubmitted slots can be released via release_reserved_upload_slot.
        assert!(release_reserved_upload_slot(
            refs2[0].slot,
            refs2[0].reserva_id,
            &mut pending,
            &mut owner
        ));
        assert_eq!(pending[6], 0);
    }

    #[test]
    fn upload_ring_growth_plan_multi_block_and_caps() {
        // One new block of 4096 slots covers 904 more reservations.
        assert_eq!(plan_upload_growth(1, 4096, 32, 4096, 5000), (1, 5000));
        // Need >1 block: 10000 slots needs 3 blocks when starting from 0.
        assert_eq!(plan_upload_growth(0, 4096, 32, 0, 10000), (3, 10000));
        // Already accepted >= want -> no growth.
        assert_eq!(plan_upload_growth(1, 4096, 32, 5000, 5000), (0, 5000));
        // Block cap reached -> no growth, partial accepted retained.
        assert_eq!(plan_upload_growth(32, 4096, 32, 0, 100), (0, 0));
        // Cap truncates growth to available block budget.
        assert_eq!(plan_upload_growth(1, 4096, 2, 0, 9000), (1, 4096));
        assert_eq!(plan_upload_growth(0, 0, 32, 0, 10), (0, 0));
    }

    #[test]
    fn upload_slot_block_local_maps_global_slots() {
        assert_eq!(upload_slot_block_local(0, 4096), (0, 0));
        assert_eq!(upload_slot_block_local(4095, 4096), (0, 4095));
        assert_eq!(upload_slot_block_local(4096, 4096), (1, 0));
        assert_eq!(upload_slot_block_local(8191, 4096), (1, 4095));
        assert_eq!(upload_slot_block_local(8192, 4096), (2, 0));
        assert_eq!(upload_slot_block_local(123, 0), (0, 0));
    }

    #[test]
    fn pso_negative_cache_hr_and_key() {
        // E_INVALIDARG is deterministic/cacheable.
        assert!(is_cacheable_pso_failure_hr(0x8007_0057u32 as i32));
        // Device lost/hung/out-of-memory/unknown are transient: never cached.
        for hr in [
            0x887A_0005u32 as i32, // DXGI_ERROR_DEVICE_REMOVED
            0x887A_0006u32 as i32, // DXGI_ERROR_DEVICE_HUNG
            0x887A_0007u32 as i32, // DXGI_ERROR_DEVICE_RESET
            0x8007_000Eu32 as i32, // E_OUTOFMEMORY
            0x8000_4005u32 as i32, // E_FAIL
            0,
        ] {
            assert!(!is_cacheable_pso_failure_hr(hr), "hr=0x{:08x}", hr as u32);
        }
        let k_cs = pso_failure_key(0x1234, 0, 0);
        let k_gfx = pso_failure_key(0x1234, 2, 0xAB);
        assert_eq!(k_cs, (0x1234, 0u8, 0));
        assert_eq!(k_gfx, (0x1234, 2u8, 0xAB));
        assert_ne!(k_cs, k_gfx);
    }

    #[test]
    fn barrier_fusion_env_and_slot_disjointness() {
        assert!(barrier_fusion_enabled_from_env(None));
        assert!(barrier_fusion_enabled_from_env(Some("")));
        assert!(barrier_fusion_enabled_from_env(Some("auto")));
        assert!(barrier_fusion_enabled_from_env(Some("on")));
        assert!(barrier_fusion_enabled_from_env(Some("1")));
        assert!(!barrier_fusion_enabled_from_env(Some("off")));
        assert!(!barrier_fusion_enabled_from_env(Some("0")));
        assert!(!barrier_fusion_enabled_from_env(Some("false")));

        let stride = 2u64 << 20;
        let layout_total = u64::from(mh_dxil::meta::K_SCRATCH_TOTAL);
        let total = 96u64 << 20;
        let mut allocs = Vec::new();
        let fast_sz = 48u64 << 10;
        // Each index-only item reserves the full 64 KiB draw-args region
        // (VS params record) plus its trash footprint, so sequential bases
        // advance by 64 KiB + trash (16 B) rounded up to 256 B = 65_792 B.
        let step = (u64::from(K_DRAW_ARGS_REGION_BYTES) + SCRATCH_TRASH_WRITE_BYTES + 255) & !255;
        assert_eq!(step, 65_792);
        for i in 0..32u32 {
            let a = try_alloc_scratch_slot(
                &allocs,
                32,
                stride,
                total,
                layout_total,
                fast_sz,
                fast_sz,
                0,
                true,
                false,
                0,
                )
            .expect("slot should fit");
            assert_eq!(a.slot, i);
            assert_eq!(a.base_offset, u64::from(i) * step);
            assert_eq!(
                a.extra_hi - a.extra_lo,
                u64::from(K_DRAW_ARGS_REGION_BYTES),
                "index_only items reserve the 64 KiB params/draw-args region"
            );
            allocs.push(a);
        }
        assert_eq!(
            allocs.last().unwrap().idx_hi,
            31 * step + fast_sz
        );
        // 33rd slot exceeds max_slots -> flush required.
        assert!(try_alloc_scratch_slot(
            &allocs,
            32,
            stride,
            total,
            layout_total,
            fast_sz,
            fast_sz,
            0,
            true,
            false,
            0,
            )
        .is_none());

        // Oversized single dispatch exceeds cap (FAST) or slot_stride (FALLBACK) -> immediate path.
        assert!(try_alloc_scratch_slot(
            &[],
            32,
            stride,
            total,
            layout_total,
            u64::from(K_SCRATCH_CAP) + 4,
            u64::from(K_SCRATCH_CAP) + 4,
            0,
            true,
            false,
            0,
            )
        .is_none());
        assert!(try_alloc_scratch_slot(
            &[],
            32,
            stride,
            total,
            layout_total,
            stride + 4,
            stride + 4,
            0,
            false,
            false,
            0,
            )
        .is_none());

        // Fallback vertex region overlap detection: slot 0 idx_region=1 MiB, vtx=[1 MiB, 1.5 MiB).
        // Slot 1 starts at 4 MiB; its idx is [4 MiB, 4 MiB+8 KiB) (safe).
        let fb0 = try_alloc_scratch_slot(
            &[],
            32,
            stride,
            total,
            layout_total,
            8192,
            1 << 20,
            512 << 10,
            false,
            false,
            0,
            )
        .unwrap();
        let fb1 = try_alloc_scratch_slot(
            &[fb0],
            32,
            stride,
            total,
            layout_total,
            8192,
            1 << 20,
            512 << 10,
            false,
            false,
            0,
            );
        assert!(fb1.is_some());

        // A slot-1 item with a large vertex region overlapping another slot's
        // live ranges is rejected; a same-base different-vtx item conflicts.
        let fb_overlap = try_alloc_scratch_slot(
            &[fb0],
            32,
            stride,
            total,
            layout_total,
            8192,
            16 << 20,
            8 << 20,
            false,
            false,
            0,
            )
        .unwrap();
        let fb_overlap2 = try_alloc_scratch_slot(
            &[fb_overlap],
            32,
            stride,
            total,
            layout_total,
            8192,
            14 << 20,
            8 << 20,
            false,
            false,
            0,
            );
        assert!(fb_overlap2.is_none());
    }

    #[test]
    fn cs_emission_order_groups_stably_and_respects_uav() {
        let keys = [(10u64, 1usize), (20, 2), (10, 1), (30, 3), (20, 2)];
        let grouped = plan_cs_emission_order(&keys, false);
        assert_eq!(grouped, vec![0, 2, 1, 4, 3]);
        let strict = plan_cs_emission_order(&keys, true);
        assert_eq!(strict, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn tier0_mode_env_policy() {
        assert_eq!(tier0_mode_from_env(None), Tier0Mode::Auto);
        assert_eq!(tier0_mode_from_env(Some("")), Tier0Mode::Auto);
        assert_eq!(tier0_mode_from_env(Some("auto")), Tier0Mode::Auto);
        assert_eq!(tier0_mode_from_env(Some("  Auto ")), Tier0Mode::Auto);
        assert_eq!(tier0_mode_from_env(Some("off")), Tier0Mode::Off);
        assert_eq!(tier0_mode_from_env(Some("0")), Tier0Mode::Off);
        assert_eq!(tier0_mode_from_env(Some("false")), Tier0Mode::Off);
        assert_eq!(tier0_mode_from_env(Some("force")), Tier0Mode::Force);
        assert_eq!(tier0_mode_from_env(Some("on")), Tier0Mode::Force);
        assert_eq!(tier0_mode_from_env(Some("1")), Tier0Mode::Force);
    }

    #[test]
    fn packed_attr_env_and_fallback_flags() {
        assert!(packed_attr_enabled_from_env(None));
        assert!(packed_attr_enabled_from_env(Some("")));
        assert!(packed_attr_enabled_from_env(Some("auto")));
        assert!(packed_attr_enabled_from_env(Some("on")));
        assert!(packed_attr_enabled_from_env(Some("1")));
        assert!(!packed_attr_enabled_from_env(Some("off")));
        assert!(!packed_attr_enabled_from_env(Some("0")));
        assert!(!packed_attr_enabled_from_env(Some("false")));

        let mut fb = FallbackCheckInput {
            convert_ok: true,
            meta_layout_hash: 0x42,
            computed_layout_hash: 0x42,
            fallback_available: true,
            fallback_max_verts: 64,
            fallback_max_prims: 64,
            fallback_vertex_bytes: 32,
            fallback_max_groups: 16,
            fallback_idx_region: 16 * 64 * 8,
            fallback_num_threads_x: 64,
            fallback_num_threads_y: 1,
            fallback_num_threads_z: 1,
            fallback_cs_size: 2048,
            fallback_vs_size: 1024,
            actual_cs_size: 2048,
            actual_vs_size: 1024,
            meta_parsed: true,
            parsed_max_verts: 64,
            parsed_max_prims: 64,
            parsed_num_threads_x: 64,
            parsed_num_threads_y: 1,
            parsed_num_threads_z: 1,
            parsed_output_topology: 2,
            fallback_flags: VARIANT_FLAG_AVAILABLE
                | VARIANT_FLAG_NAN_SANITIZED
                | VARIANT_FLAG_PACKED_ATTR,
            ..Default::default()
        };
        assert_eq!(validate_fallback_variant(&fb), FastReject::None);
        fb.fallback_flags |= 1 << 12;
        assert_eq!(
            validate_fallback_variant(&fb),
            FastReject::FallbackFlagsInvalid
        );
    }

    #[test]
    fn dynamic_small_fallback_stride_packs_32_disjoint_slots() {
        // Realistic FALLBACK meta: idx_region is huge (~128 MiB for ms_game),
        // while a 9x9 chunk only uses ~96 KiB of vertices and ~48 KiB of
        // indices. The dynamic stride is ~96 KiB, so 32 slots stay compact and
        // disjoint (idx ranges span ~3 MiB < 128 MiB vertex offset).
        let stride = 96u64 << 10;
        let layout_total = u64::from(mh_dxil::meta::K_SCRATCH_TOTAL);
        let total = 96u64 << 20;
        // Vertex region starts at idx_region; keep it inside the compact
        // 48 MiB data arena while staying disjoint from other slots' data.
        let idx_region = 40u64 << 20;
        let used_idx_bytes = 48u64 << 10;
        let used_vtx_bytes = 96u64 << 10;
        let mut allocs = Vec::new();
        for i in 0..32u32 {
            let a = try_alloc_scratch_slot(
                &allocs,
                32,
                stride,
                total,
                layout_total,
                used_idx_bytes,
                idx_region,
                used_vtx_bytes,
                false,
                false,
                0,
            )
            .expect("fallback slot should fit");
            assert_eq!(a.slot, i);
            assert_eq!(a.base_offset, u64::from(i) * stride);
            assert_eq!(a.idx_lo, a.base_offset);
            assert_eq!(a.idx_hi, a.base_offset + used_idx_bytes);
            assert_eq!(a.vtx_lo, a.base_offset + idx_region);
            assert_eq!(a.vtx_hi, a.base_offset + idx_region + used_vtx_bytes);
            allocs.push(a);
        }
        for (i, a) in allocs.iter().enumerate() {
            assert!(a.idx_hi < a.vtx_lo);
            for b in allocs.iter().skip(i + 1) {
                assert!(
                    !ranges_overlap(a.idx_lo, a.idx_hi, b.idx_lo, b.idx_hi)
                        && !ranges_overlap(a.idx_lo, a.idx_hi, b.vtx_lo, b.vtx_hi)
                        && !ranges_overlap(a.vtx_lo, a.vtx_hi, b.idx_lo, b.idx_hi)
                        && !ranges_overlap(a.vtx_lo, a.vtx_hi, b.vtx_lo, b.vtx_hi),
                    "dynamic fallback slots overlap: {a:?} vs {b:?}"
                );
            }
        }
        let span = allocs.last().unwrap().base_offset + stride;
        assert_eq!(span, 32 * stride);
        assert!(span < idx_region);
        assert!(span < u64::from(K_SCRATCH_CAP));
        // 33rd exceeds max_slots -> flush required.
        assert!(try_alloc_scratch_slot(
            &allocs,
            32,
            stride,
            total,
            layout_total,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            false,
            false,
            0,
            )
        .is_none());
    }

    #[test]
    fn windowed_fast_slot_packs_and_rejects_foreign_overlap() {
        let total = 96u64 << 20;
        let slot_base = 3u64 * SCRATCH_FAST_SLOT_STRIDE;
        let item = 48u64 << 10;
        let stride = SCRATCH_FAST_SLOT_STRIDE;
        let step = (u64::from(K_DRAW_ARGS_REGION_BYTES) + SCRATCH_TRASH_WRITE_BYTES + 255) & !255;
        let mut own = Vec::new();
        for k in 0..4u32 {
            let a = try_alloc_scratch_windowed(
                &own,
                &[],
                k,
                slot_base,
                stride,
                stride,
                total,
                item,
                8192,
                0,
                true,
                false,
                0,
                )
            .expect("fast window should pack");
            assert_eq!(a.base_offset, slot_base + u64::from(k) * step);
            assert_eq!(a.extra_lo, a.base_offset + u64::from(K_DRAW_ARGS_OFFSET));
            // index_only items reserve the full 64 KiB params/draw-args region.
            assert_eq!(a.extra_hi - a.extra_lo, u64::from(K_DRAW_ARGS_REGION_BYTES));
            own.push(a);
        }
        // Foreign CL item at another 4 MiB slot base is disjoint; one inside
        // this CL's window overlaps.
        let other = try_alloc_scratch_windowed(
            &[],
            &[],
            5,
            5 * SCRATCH_FAST_SLOT_STRIDE,
            stride,
            stride,
            total,
            item,
            8192,
            0,
            true,
            false,
            0,
            )
        .unwrap();
        assert!(try_alloc_scratch_windowed(
            &[],
            &[other],
            4,
            4 * SCRATCH_FAST_SLOT_STRIDE,
            stride,
            stride,
            total,
            item,
            8192,
            0,
            true,
            false,
            0,
            )
        .is_some());
        // A foreign allocation whose idx overlaps the candidate window rejects.
        let overlapping_foreign = ScratchSlotAlloc {
            base_offset: slot_base + 4096,
            idx_lo: slot_base + 4096,
            idx_hi: slot_base + 4096 + item,
            ..Default::default()
        };
        assert!(try_alloc_scratch_windowed(
            &[],
            &[overlapping_foreign],
            0,
            slot_base,
            stride,
            stride,
            total,
            item,
            8192,
            0,
            true,
            false,
            0,
            )
        .is_none());
    }

    #[test]
    fn fallback_at_base_isolates_cl_bases_and_extra_ranges() {
        let total = 96u64 << 20;
        let idx_region = 8u64 << 20;
        let used_idx = 48u64 << 10;
        let used_vtx = 96u64 << 10;
        let base0 = 32u64 << 20; // within the 48 MiB data arena
        // Two CL fallback bases packed at dynamic stride (used_vtx) are disjoint
        // even though idx_region is large.
        let b0 = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            base0,
            total,
            used_idx,
            idx_region,
            used_vtx,
            false,
            false,
            0,
            )
        .expect("fallback base 0");
        let b1 = try_alloc_scratch_at_base(
            &[b0],
            &[],
            1,
            base0 + used_vtx,
            total,
            used_idx,
            idx_region,
            used_vtx,
            false,
            false,
            0,
            )
        .expect("fallback base 1 packed by dynamic stride");
        assert_eq!(b1.vtx_lo, b0.vtx_hi);
        // Same base as foreign CL overlaps and is rejected.
        assert!(try_alloc_scratch_at_base(
            &[],
            &[b0],
            0,
            base0,
            total,
            used_idx,
            idx_region,
            used_vtx,
            false,
            false,
            0,
            )
        .is_none());
        // The real write-only trash footprint (<=16 B at K_TRASH_OFFSET) is
        // isolated: a shifted item whose live extra/count lands inside the
        // previous item's trash write range is rejected.
        let f_trash_probe_base = base0 + (64u64 << 10);
        let b_probe = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            f_trash_probe_base,
            total,
            used_idx,
            idx_region,
            0,
            true,
            false,
            0,
            )
        .unwrap();
        let mut f_after = try_alloc_scratch_at_base(
            &[],
            &[],
            1,
            f_trash_probe_base + (64u64 << 10),
            total,
            used_idx,
            idx_region,
            0,
            true,
            false,
            0,
            )
        .unwrap();
        // Re-position candidate live extra exactly over b_probe's trash range.
        f_after.extra_lo = b_probe.trash_lo;
        f_after.extra_hi = b_probe.trash_lo + 20;
        assert!(b_probe.conflicts_with(&f_after));
        // Trash-vs-trash overlap is allowed (write-only sinks).
        let mut t_only = f_after;
        t_only.extra_lo = 0;
        t_only.extra_hi = 0;
        t_only.base_offset = b_probe.base_offset + 256;
        t_only.trash_lo = b_probe.trash_lo + 256;
        t_only.trash_hi = b_probe.trash_hi + 256;
        assert!(!b_probe.conflicts_with(&t_only));
        // Symmetric direction: candidate trash over the other item's live extra.
        let mut t_live_overlap = f_after;
        t_live_overlap.extra_lo = 0;
        t_live_overlap.extra_hi = 0;
        t_live_overlap.trash_lo = b_probe.extra_lo;
        t_live_overlap.trash_hi = b_probe.extra_lo + SCRATCH_TRASH_WRITE_BYTES;
        assert!(b_probe.conflicts_with(&t_live_overlap));
        let extra = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            0,
            total,
            used_idx,
            idx_region,
            0,
            true,
            true,
            0,
            )
        .unwrap();
        // Compacted items reserve the full 64 KiB draw-args region, covering
        // both per-group DRAW_INDEXED records and K_INDIRECT_COUNT_OFFSET.
        assert_eq!(
            extra.extra_hi - extra.extra_lo,
            u64::from(K_DRAW_ARGS_REGION_BYTES)
        );
        // Compacted draw-args windows overlap detection.
        let f0 = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            0,
            total,
            used_idx,
            idx_region,
            0,
            false,
            true,
            0,
            )
        .unwrap();
        let overlap_extra = ScratchSlotAlloc {
            base_offset: 256,
            idx_lo: 256,
            idx_hi: 256 + 64,
            extra_lo: f0.extra_lo,
            extra_hi: f0.extra_lo + 64,
            ..Default::default()
        };
        assert!(try_alloc_scratch_at_base(
            &[],
            &[f0],
            1,
            256,
            total,
            used_idx,
            idx_region,
            0,
            false,
            true,
            0,
            )
        .is_none());
        let _ = (b1, overlap_extra);
        assert_eq!(extra.trash_hi - extra.trash_lo, SCRATCH_TRASH_WRITE_BYTES);
        // Base beyond total - SCRATCH_ITEM_MAX_REL is rejected.
        assert!(try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            total,
            total,
            used_idx,
            idx_region,
            0,
            false,
            false,
            0,
            )
        .is_none());
    }

    #[test]
    fn trash_and_compacted_count_ranges_are_isolated_without_capacity_collapse() {
        let total = 96u64 << 20;
        let start = 0u64;
        let max_base = total - SCRATCH_ITEM_MAX_REL;
        let used_idx = 48u64 << 10;
        let idx_region = 16u64 << 20;

        // Compacted items reserve the whole 64 KiB draw-args region, which
        // covers both per-group DRAW_INDEXED records (up to 3264*20 = 65280 B)
        // and K_INDIRECT_COUNT_OFFSET (65520..65524).
        let compacted_max = u64::from(K_MAX_FAST_GROUPS) * 20;
        assert_eq!(compacted_max, 65_280);
        let c = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            start,
            total,
            compacted_max.max(256),
            idx_region,
            0,
            true,
            true,
            0,
            )
        .expect("compacted allocation");
        let count_off = u64::from(mh_dxil::meta::K_INDIRECT_COUNT_OFFSET);
        assert!(c.extra_lo - c.base_offset <= count_off);
        assert!(c.extra_hi - c.base_offset >= count_off + 4);
        assert_eq!(c.extra_hi - c.extra_lo, u64::from(K_DRAW_ARGS_REGION_BYTES));
        assert_eq!(c.trash_lo, start + u64::from(K_TRASH_OFFSET));
        assert_eq!(c.trash_hi - c.trash_lo, SCRATCH_TRASH_WRITE_BYTES);

        // Non-compacted items reserve exactly the 20-byte DRAW_INDEXED arg write.
        let n = try_alloc_scratch_at_base(
            &[],
            &[],
            1,
            start + (2u64 << 20),
            total,
            used_idx,
            idx_region,
            0,
            false,
            false,
            0,
            )
        .expect("non-compacted allocation");
        assert_eq!(n.extra_hi - n.extra_lo, 20);
        assert_eq!(n.extra_lo, start + (2u64 << 20) + u64::from(K_DRAW_ARGS_OFFSET));

        // Conflict matrix: live-vs-trash (both directions) conflicts, trash-vs-trash
        // is allowed.
        let mut live_over_trash = c;
        live_over_trash.base_offset = c.base_offset + 64;
        live_over_trash.idx_lo = c.trash_lo;
        live_over_trash.idx_hi = c.trash_lo + 4;
        live_over_trash.vtx_lo = 0;
        live_over_trash.vtx_hi = 0;
        live_over_trash.extra_lo = 0;
        live_over_trash.extra_hi = 0;
        live_over_trash.trash_lo = 0;
        live_over_trash.trash_hi = 0;
        assert!(c.conflicts_with(&live_over_trash));
        assert!(live_over_trash.conflicts_with(&c));

        let mut trash_over_live = c;
        trash_over_live.base_offset = c.base_offset + 128;
        trash_over_live.idx_lo = 0;
        trash_over_live.idx_hi = 0;
        trash_over_live.vtx_lo = 0;
        trash_over_live.vtx_hi = 0;
        trash_over_live.extra_lo = 0;
        trash_over_live.extra_hi = 0;
        trash_over_live.trash_lo = c.extra_lo;
        trash_over_live.trash_hi = c.extra_lo + 4;
        assert!(c.conflicts_with(&trash_over_live));
        assert!(trash_over_live.conflicts_with(&c));

        let mut trash_over_trash = c;
        trash_over_trash.base_offset = c.base_offset + 256;
        trash_over_trash.idx_lo = 0;
        trash_over_trash.idx_hi = 0;
        trash_over_trash.vtx_lo = 0;
        trash_over_trash.vtx_hi = 0;
        trash_over_trash.extra_lo = 0;
        trash_over_trash.extra_hi = 0;
        trash_over_trash.trash_lo = c.trash_lo + 8;
        trash_over_trash.trash_hi = c.trash_lo + 24;
        assert!(!c.conflicts_with(&trash_over_trash));
        assert!(!trash_over_trash.conflicts_with(&c));

        // find_free_scratch_base must skip a candidate whose live extra lands
        // inside an obstacle trash range and one whose trash overlaps live.
        let obstacles_live = vec![
            (c.idx_lo, c.idx_hi),
            (c.vtx_lo, c.vtx_hi),
            (c.extra_lo, c.extra_hi),
        ];
        let obstacles_trash = [(c.trash_lo, c.trash_hi)];
        // Force candidate base so its live extra starts at c.trash_lo.
        let probe_base = c.trash_lo - u64::from(K_DRAW_ARGS_OFFSET);
        let found = find_free_scratch_base(
            &obstacles_live,
            &obstacles_trash,
            &[],
            start,
            max_base,
            total,
            compacted_max.max(256),
            idx_region,
            0,
            true,
            true,
            0,
            )
        .expect("a non-conflicting compacted base must exist");
        assert_ne!(found, probe_base);
        let found_alloc = make_scratch_alloc(
            0,
            found,
            total,
            compacted_max.max(256),
            idx_region,
            0,
            true,
            true,
            0,
            )
        .unwrap();
        assert!(!found_alloc.conflicts_with(&c));

        // Non-index-only bounds are validated explicitly too.
        assert!(try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            start,
            total,
            u64::from(K_SCRATCH_CAP) + 4,
            1024,
            0,
            false,
            false,
            0,
            )
        .is_none());
        assert!(try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            start,
            total,
            used_idx,
            u64::from(K_SCRATCH_CAP),
            4096,
            false,
            false,
            0,
            )
        .is_none());

        // Property sweep over mixed shapes: every accepted item is disjoint from
        // all previous live ranges and all previous trash ranges, while trash
        // may overlap other trash.
        let shapes: &[(u64, u64, u64, bool, bool)] = &[
            (48 << 10, 16 << 20, 96 << 10, false, false),
            (65_280, 16 << 20, 0, true, true),
            (256, 1 << 20, 0, true, false),
            (4096, 8 << 20, 8192, true, true),
        ];
        let mut live_obstacles: Vec<(u64, u64)> = Vec::new();
        let mut trash_obstacles: Vec<(u64, u64)> = Vec::new();
        for &(ui, ir, uv, io, cp) in shapes {
            let base = find_free_scratch_base(
                &live_obstacles,
                &trash_obstacles,
                &[],
                start,
                max_base,
                total,
                ui,
                ir,
                uv,
                io,
                cp,
                0,
                )
            .expect("shape must fit in fallback zone");
            let a = make_scratch_alloc(0, base, total, ui, ir, uv, io, cp, 0).unwrap();
            for &(lo, hi) in &a.live_ranges() {
                if lo >= hi {
                    continue;
                }
                for &(olo, ohi) in live_obstacles.iter().chain(trash_obstacles.iter()) {
                    assert!(!ranges_overlap(lo, hi, olo, ohi));
                }
            }
            let (tlo, thi) = a.trash_range();
            for &(olo, ohi) in &live_obstacles {
                assert!(!ranges_overlap(tlo, thi, olo, ohi));
            }
            for &(lo, hi) in &a.live_ranges() {
                if lo < hi {
                    live_obstacles.push((lo, hi));
                }
            }
            trash_obstacles.push((tlo, thi));
        }
    }

    #[test]
    fn trash_footprint_tracks_vertex_bytes_for_redirected_store_outputs() {
        let total = 96u64 << 20;
        let start = 24u64 << 20;
        let max_base = total - SCRATCH_ITEM_MAX_REL;
        let idx_region = 16u64 << 20;
        let used_idx = 256u64;
        assert_eq!(scratch_trash_write_len(0), SCRATCH_TRASH_WRITE_BYTES);
        assert_eq!(scratch_trash_write_len(36), 48);
        assert_eq!(scratch_trash_write_len(128), 128);

        let a = try_alloc_scratch_at_base(
            &[],
            &[],
            0,
            start,
            total,
            used_idx,
            idx_region,
            0,
            false,
            false,
            128,
        )
        .expect("fallback item with vertex_bytes=128");
        assert_eq!(a.trash_lo, start + u64::from(K_TRASH_OFFSET));
        assert_eq!(a.trash_hi - a.trash_lo, 128);

        // A live range at TRASH+64 (beyond a naive 16-byte model) must conflict.
        let live_at_plus64 = ScratchSlotAlloc {
            idx_lo: a.trash_lo + 64,
            idx_hi: a.trash_lo + 96,
            ..Default::default()
        };
        assert!(a.conflicts_with(&live_at_plus64));
        assert!(live_at_plus64.conflicts_with(&a));
        // Exactly at the end of the 128-byte window is allowed.
        let live_at_end = ScratchSlotAlloc {
            idx_lo: a.trash_hi,
            idx_hi: a.trash_hi + 32,
            ..Default::default()
        };
        assert!(!a.conflicts_with(&live_at_end));

        // find_free_scratch_base must reject a base whose live extra lands
        // inside the 128-byte trash window and skip past it.
        let obstacles_live = vec![
            (a.idx_lo, a.idx_hi),
            (a.vtx_lo, a.vtx_hi),
            (a.extra_lo, a.extra_hi),
        ];
        let obstacles_trash = vec![(a.trash_lo, a.trash_hi)];
        let probe_base = start + (64u64 << 10); // extra starts exactly at a.trash_lo
        let found = find_free_scratch_base(
            &obstacles_live,
            &obstacles_trash,
            &[],
            probe_base,
            max_base,
            total,
            used_idx,
            idx_region,
            0,
            false,
            false,
            128,
        )
        .expect("a free base after the trash window must exist");
        assert!(
            found >= probe_base + 256,
            "candidate at trash+64 must be skipped: found={found} probe={probe_base}"
        );
        assert_ne!(found, probe_base);
    }

    #[test]
    fn max_inflight_env_parser_and_wait_target() {
        assert_eq!(max_inflight_from_env(None), 12);
        assert_eq!(max_inflight_from_env(Some("")), 12);
        assert_eq!(max_inflight_from_env(Some("  ")), 12);
        assert_eq!(max_inflight_from_env(Some("0")), 0);
        assert_eq!(max_inflight_from_env(Some("off")), 0);
        assert_eq!(max_inflight_from_env(Some("OFF")), 0);
        assert_eq!(max_inflight_from_env(Some("false")), 0);
        assert_eq!(max_inflight_from_env(Some("1")), 1);
        assert_eq!(max_inflight_from_env(Some(" 12 ")), 12);
        assert_eq!(max_inflight_from_env(Some("256")), 256);
        assert_eq!(max_inflight_from_env(Some("257")), 12);
        assert_eq!(max_inflight_from_env(Some("-1")), 12);
        assert_eq!(max_inflight_from_env(Some("abc")), 12);

        set_max_inflight_override(Some(2));
        assert_eq!(max_inflight_submissions(), 2);
        set_max_inflight_override(Some(0));
        assert_eq!(max_inflight_submissions(), 0);
        set_max_inflight_override(Some(999));
        assert_eq!(max_inflight_submissions(), 256);
        set_max_inflight_override(None);

        // Zero-cost below cap and disabled cases.
        assert_eq!(inflight_wait_target(4, 0, 12), None);
        assert_eq!(inflight_wait_target(12, 0, 0), None);
        assert_eq!(inflight_wait_target(12, 12, 12), None);
        assert_eq!(inflight_wait_target(12, 20, 12), None);
        assert_eq!(inflight_wait_target(0, 0, 12), None);
        // At/over cap: wait for oldest fence that leaves room for the new one.
        assert_eq!(inflight_wait_target(12, 0, 12), Some(1));
        assert_eq!(inflight_wait_target(13, 0, 12), Some(2));
        assert_eq!(inflight_wait_target(5, 2, 2), Some(4));
        assert_eq!(inflight_wait_target(3, 0, 1), Some(3));
        // Saturation/wrap-safe arithmetic never panics.
        assert_eq!(inflight_wait_target(u64::MAX, 0, 12), Some(u64::MAX - 11));
        assert_eq!(inflight_wait_target(1, u64::MAX, 12), None);
    }

    #[test]
    fn scratch_batch_cap_matches_ring_slots() {
        assert_eq!(SCRATCH_FUSION_BATCH_CAP, 32);
        assert_eq!(SCRATCH_FAST_SLOTS, 12);
        assert_ne!(
            SCRATCH_FUSION_BATCH_CAP, SCRATCH_FAST_SLOTS,
            "fusion batch cap is independent from physical FAST slot count"
        );
        assert!(!scratch_batch_full(0, SCRATCH_FUSION_BATCH_CAP));
        assert!(!scratch_batch_full(31, SCRATCH_FUSION_BATCH_CAP));
        assert!(scratch_batch_full(32, SCRATCH_FUSION_BATCH_CAP));
        assert!(scratch_batch_full(300, SCRATCH_FUSION_BATCH_CAP));
        assert!(!scratch_batch_full(0, 32));
        assert!(scratch_batch_full(32, 32));
        assert!(!scratch_batch_full(0, 16));
        assert!(scratch_batch_full(16, 16));
        // Degenerate fusion_batch_cap=0 still caps at 1.
        assert!(!scratch_batch_full(0, 0));
        assert!(scratch_batch_full(1, 0));
    }

    #[test]
    fn find_free_scratch_base_intervals_alignment_and_exhaustion() {
        let total = 96u64 << 20;
        let max_base = total - SCRATCH_ITEM_MAX_REL;
        let start = 1u64 << 20;
        // Obstacle [0,1024) with item idx len 256 forbids bases 0..1023.
        let b = find_free_scratch_base(
            &[(0, 1024)],
            &[],
            &[],
            start,
            max_base,
            total,
            256,
            8192,
            0,
            false,
            false,
            0,
            )
        .unwrap();
        assert_eq!(b % 256, 0);
        assert_eq!(b, start); // obstacle below start doesn't affect it
        // Obstacle exactly at start: [start, start+1024) => base jumps by 1024.
        let b = find_free_scratch_base(
            &[(start, start + 1024)],
            &[],
            &[],
            start,
            max_base,
            total,
            256,
            8192,
            0,
            false,
            false,
            0,
            )
        .unwrap();
        assert_eq!(b, start + 1024);
        // Exact forbidden base collision.
        let b = find_free_scratch_base(
            &[],
            &[],
            &[start, start + 256],
            start,
            max_base,
            total,
            256,
            8192,
            0,
            false,
            false,
            0,
            )
        .unwrap();
        assert_eq!(b, start + 512);
        // Exhaustion: obstacle covers the whole base window.
        assert!(find_free_scratch_base(
            &[(0, total)],
            &[],
            &[],
            start,
            max_base,
            total,
            256,
            8192,
            0,
            false,
            false,
            0,
            )
        .is_none());
        assert!(find_free_scratch_base(
            &[],
            &[],
            &[],
            start,
            max_base,
            total,
            0,
            8192,
            0,
            false,
            false,
            0,
            )
        .is_none());
    }

    #[test]
    fn fallback_base_300_allocations_fast_and_disjoint() {
        let total = 96u64 << 20;
        let max_base = total - SCRATCH_ITEM_MAX_REL;
        let start = 0u64;
        let idx_region = 4096u64;
        let used_idx = 4096u64;
        let used_vtx = 4096u64;
        let mut obstacles: Vec<(u64, u64)> = Vec::new();
        let mut obstacle_trash: Vec<(u64, u64)> = Vec::new();
        let mut bases: Vec<u64> = Vec::new();
        let t0 = std::time::Instant::now();
        for _ in 0..300 {
            let base = find_free_scratch_base(
                &obstacles,
                &obstacle_trash,
                &[],
                start,
                max_base,
                total,
                used_idx,
                idx_region,
                used_vtx,
                false,
                false,
                0,
                )
            .expect("fallback base should fit for 300 sequential allocations");
            assert_eq!(base % 256, 0);
            let alloc = make_scratch_alloc(
                0,
                base,
                total,
                used_idx,
                idx_region,
                used_vtx,
                false,
                false,
                0,
                )
            .unwrap();
            // Must not overlap any prior allocation (distinct-CL disjointness).
            for &(lo, hi) in &obstacles {
                assert!(!ranges_overlap(alloc.idx_lo, alloc.idx_hi, lo, hi));
                assert!(!ranges_overlap(alloc.vtx_lo, alloc.vtx_hi, lo, hi));
                assert!(!ranges_overlap(alloc.extra_lo, alloc.extra_hi, lo, hi));
            }
            bases.push(base);
            obstacles.push((alloc.idx_lo, alloc.idx_hi));
            obstacles.push((alloc.vtx_lo, alloc.vtx_hi));
            obstacles.push((alloc.extra_lo, alloc.extra_hi));
            let (tlo, thi) = alloc.trash_range();
            if tlo < thi {
                obstacle_trash.push((tlo, thi));
            }
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "300 fallback allocations took {elapsed:?}"
        );
        bases.sort_unstable();
        bases.dedup();
        assert_eq!(bases.len(), 300, "all fallback bases must be unique");
        eprintln!(
            "[fallback-alloc] 300 allocations idx_region=143MiB used_vtx=4096 elapsed={:?}",
            elapsed
        );
    }

    #[test]
    fn fallback_base_103kb_stride_150_allocations_fast() {
        let total = 96u64 << 20;
        let max_base = total - SCRATCH_ITEM_MAX_REL;
        let start = 0u64;
        let idx_region = 103_680u64;
        let used_idx = 103_680u64;
        let used_vtx = 103_680u64;
        let mut obstacles: Vec<(u64, u64)> = Vec::new();
        let mut obstacle_trash: Vec<(u64, u64)> = Vec::new();
        let mut last_base = 0u64;
        let t0 = std::time::Instant::now();
        for i in 0..150 {
            let base = find_free_scratch_base(
                &obstacles,
                &obstacle_trash,
                &[],
                start,
                max_base,
                total,
                used_idx,
                idx_region,
                used_vtx,
                false,
                false,
                0,
                )
            .unwrap_or_else(|| panic!("fallback base {i} should fit"));
            if i > 0 {
                assert!(base > last_base, "bases must advance without overlap");
            }
            last_base = base;
            let alloc = make_scratch_alloc(
                0, base, total, used_idx, idx_region, used_vtx, false, false,
                0,
                )
            .unwrap();
            obstacles.push((alloc.idx_lo, alloc.idx_hi));
            obstacles.push((alloc.vtx_lo, alloc.vtx_hi));
            obstacles.push((alloc.extra_lo, alloc.extra_hi));
            let (tlo, thi) = alloc.trash_range();
            if tlo < thi {
                obstacle_trash.push((tlo, thi));
            }
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "150 fallback allocations took {elapsed:?}"
        );
        eprintln!(
            "[fallback-alloc] 150 allocations stride=103680 idx_region=143MiB elapsed={:?}",
            elapsed
        );
    }

    /// B1 regression: owners carry the recording generation so Reset + re-record
    /// of the same CL before the previous submission's fence completes never
    /// reuses/absorbs the old owner or drains the new ranges early.
    #[test]
    fn scratch_owner_generation_isolates_reset_rerecord() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct Owner {
            cl: u64,
            gen: u64,
            as_kind: bool,
            fence: u64,
            base: u64,
            ranges: Vec<(u64, u64)>,
        }
        fn active(owner: &Owner, cl: u64, gen: u64, as_kind: bool, base: u64) -> bool {
            scratch_owner_active(owner.cl, owner.gen, cl, gen)
                && owner.as_kind == as_kind
                && owner.base == base
        }
        fn seal(owners: &mut [Owner], cl: u64, gen: u64, fence: u64) {
            for o in owners.iter_mut() {
                if scratch_owner_should_seal(o.cl, o.gen, o.fence, cl, gen) {
                    o.fence = fence;
                }
            }
        }
        fn drain(owners: &mut Vec<Owner>, completed: u64) {
            owners.retain(|o| !scratch_owner_should_drain(o.fence, completed));
        }
        fn release_unsubmitted(owners: &mut Vec<Owner>, cl: u64) {
            owners.retain(|o| {
                !scratch_owner_should_release_unsubmitted(o.cl, o.fence, cl)
            });
        }

        const CL1: u64 = 1;
        const CL2: u64 = 2;
        let mut owners: Vec<Owner> = Vec::new();
        // CL1 generation 1: AS + FAST owners, sealed by submission fence 10.
        owners.push(Owner {
            cl: CL1,
            gen: 1,
            as_kind: true,
            fence: 0,
            base: 0,
            ranges: vec![(0, u64::from(mh_dxil::meta::K_SCRATCH_TOTAL))],
        });
        owners.push(Owner {
            cl: CL1,
            gen: 1,
            as_kind: false,
            fence: 0,
            base: 0x0200_0000,
            ranges: vec![(0x0200_0000, 0x0200_1000)],
        });
        // A foreign CL2 owner must be untouched by CL1 reset/drain bookkeeping.
        owners.push(Owner {
            cl: CL2,
            gen: 1,
            as_kind: false,
            fence: 0,
            base: 0x0280_0000,
            ranges: vec![(0x0280_0000, 0x0280_1000)],
        });
        seal(&mut owners, CL1, 1, 10);
        seal(&mut owners, CL2, 1, 50);
        assert_eq!(owners[0].fence, 10);
        assert_eq!(owners[2].fence, 50);

        // Reset CL1 before fence 10 completes: generation increments; submitted
        // owners are NOT released as unsubmitted.
        let gen2 = 2;
        release_unsubmitted(&mut owners, CL1);
        assert_eq!(owners.len(), 3, "submitted fence-10 owners must stay");
        // New recording must not find/absorb the old-generation owners.
        for (as_kind, base) in [(true, 0u64), (false, 0x0200_0000u64)] {
            assert!(!owners
                .iter()
                .any(|o| active(o, CL1, gen2, as_kind, base)));
        }
        owners.push(Owner {
            cl: CL1,
            gen: gen2,
            as_kind: true,
            fence: 0,
            base: 0,
            ranges: vec![(0, u64::from(mh_dxil::meta::K_SCRATCH_TOTAL))],
        });
        owners.push(Owner {
            cl: CL1,
            gen: gen2,
            as_kind: false,
            fence: 0,
            base: 0x600_2000,
            ranges: vec![(0x600_2000, 0x600_3000)],
        });
        // Old generation fence is still 10 and must not be sealed by the new
        // submission; new generation seals with fence 20.
        seal(&mut owners, CL1, gen2, 20);
        assert_eq!(owners[0].fence, 10);
        assert_eq!(owners[1].fence, 10);
        assert_eq!(owners[3].fence, 20);
        assert_eq!(owners[4].fence, 20);
        assert_eq!(owners[2].fence, 50, "CL2 fence untouched");

        // Completed fence 10 drains only the old CL1/gen1 owners; the active
        // CL1/gen2 ranges stay protected (both AS and non-AS) and CL2's
        // in-flight owner is untouched.
        drain(&mut owners, 10);
        assert_eq!(owners.len(), 3);
        assert!(owners.iter().any(|o| o.cl == CL1 && o.gen == gen2 && o.as_kind));
        assert!(owners
            .iter()
            .any(|o| o.cl == CL1 && o.gen == gen2 && !o.as_kind));
        assert!(!owners.iter().any(|o| o.cl == CL1 && o.gen == 1));
        assert!(owners.iter().any(|o| o.cl == CL2 && o.fence == 50));

        // Completed fence 20 releases the new generation, not CL2.
        drain(&mut owners, 20);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].cl, CL2);
        drain(&mut owners, 50);
        assert!(owners.is_empty());

        // An unsubmitted owner (fence == 0) from an abandoned recording is
        // released on reset, while the new recording seals normally.
        let mut abandoned = vec![
            Owner {
                cl: CL1,
                gen: 3,
                as_kind: true,
                fence: 0,
                base: 0,
                ranges: vec![(0, u64::from(mh_dxil::meta::K_SCRATCH_TOTAL))],
            },
            Owner {
                cl: CL1,
                gen: 4,
                as_kind: false,
                fence: 0,
                base: 0x0200_0000,
                ranges: vec![(0x0200_0000, 0x0200_1000)],
            },
        ];
        release_unsubmitted(&mut abandoned, CL1);
        assert!(abandoned.is_empty());
        // New generation owner with fence 0 survives drain until sealed.
        abandoned.push(Owner {
            cl: CL1,
            gen: 5,
            as_kind: true,
            fence: 0,
            base: 0,
            ranges: vec![(0, u64::from(mh_dxil::meta::K_SCRATCH_TOTAL))],
        });
        drain(&mut abandoned, 100);
        assert_eq!(abandoned.len(), 1);
        seal(&mut abandoned, CL1, 5, 30);
        assert_eq!(abandoned[0].fence, 30);
        drain(&mut abandoned, 29);
        assert_eq!(abandoned.len(), 1);
        drain(&mut abandoned, 30);
        assert!(abandoned.is_empty());
    }

    /// v0.10.9 regression (adapted to v0.10.11 scratch API): a CL recording
    /// more than 32 `DispatchMesh` calls with variable `SetMeshOutputCounts(v, p)`
    /// output sizes fills all 32 scratch slots, stalls only at the ring cap,
    /// and recycles slot bases after the fence.
    #[test]
    fn scratch_ring_recycles_over_32_draws_with_variable_counts() {
        let layout_total = u64::from(mh_dxil::meta::K_SCRATCH_TOTAL);
        let total = scratch_pool_total_bytes(96);
        let idx_region = 24u64 << 20;
        let stride = 256u64;
        let mut pending: Vec<ScratchSlotAlloc> = Vec::new();
        let mut submitted = 0u64;
        let mut seen_bases: Vec<u64> = Vec::new();
        let mut draws = 0usize;
        let mut stalls = 0usize;
        for draw in 0..40u32 {
            // Variable SetMeshOutputCounts: primitives 0..=3, vertices 0..=4.
            let prims = draw % 4;
            let verts = (draw / 4) % 5;
            let used_idx = u64::from(prims.max(1)) * 12; // 1..=3 tris * 12 B
            let used_vtx = u64::from(verts.max(1)) * 32;
            let mut alloc = try_alloc_scratch_slot(
                &pending,
                32,
                stride,
                total,
                layout_total,
                used_idx,
                idx_region,
                used_vtx,
                false,
                false,
                0,
            );
            if alloc.is_none() {
                // Ring full at 32 pending draws: seal a submission and recycle.
                assert_eq!(pending.len(), 32, "must stall only at the 32-slot cap");
                stalls += 1;
                submitted += 1;
                let fence = submitted;
                let in_flight = std::mem::take(&mut pending);
                assert!(!in_flight.is_empty());
                // Before the fence completes the sealed owners stay in flight.
                for _ in &in_flight {
                    assert!(!scratch_owner_should_drain(fence, fence - 1));
                }
                // Fence completes before the same CL re-records this batch.
                for _ in &in_flight {
                    assert!(scratch_owner_should_drain(fence, fence));
                }
                alloc = try_alloc_scratch_slot(
                    &pending,
                    32,
                    stride,
                    total,
                    layout_total,
                    used_idx,
                    idx_region,
                    used_vtx,
                    false,
                    false,
                    0,
                );
                assert!(alloc.is_some(), "slot must recycle after fence");
            }
            let alloc = alloc.unwrap();
            assert_eq!(alloc.idx_hi - alloc.idx_lo, used_idx);
            assert_eq!(alloc.vtx_hi - alloc.vtx_lo, used_vtx);
            assert_eq!(
                alloc.extra_hi - alloc.extra_lo,
                u64::from(K_INDIRECT_DRAW_ARG_STRIDE)
            );
            seen_bases.push(alloc.base_offset);
            pending.push(alloc);
            draws += 1;
        }
        assert_eq!(draws, 40, "all 40 draws were recorded across two batches");
        assert_eq!(stalls, 1, "exactly one 32-slot seal boundary crossed");
        assert_eq!(pending.len(), 8);
        assert_eq!(pending[0].slot, 0);
        assert_eq!(pending[0].base_offset, 0);
        assert_eq!(
            seen_bases.iter().filter(|&&b| b == 0).count(),
            2,
            "slot 0 recycled exactly once after the fence"
        );
        // No two batches ever share a slot base while both are in flight.
        for i in 0..seen_bases.len() {
            for j in (i + 1)..seen_bases.len() {
                let same_batch = (i < 32) == (j < 32);
                if !same_batch {
                    continue;
                }
                assert_ne!(seen_bases[i], seen_bases[j]);
            }
        }
    }

    /// v0.10.9 regression (adapted to v0.10.12 compact scratch API): two CLs
    /// recording in parallel own disjoint scratch windows (no cross-CL reuse)
    /// and independent recording generations. Uses the index-only packed path
    /// inside each CL's 4 MiB FAST window (64 KiB VS params record + trash).
    #[test]
    fn two_parallel_cls_scratch_windows_are_disjoint() {
        use std::sync::{Arc, Barrier};

        let total = scratch_pool_total_bytes(96);
        let idx_region = 24u64 << 20;
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for cl in 0..2u64 {
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                // Each CL owns a distinct 4 MiB fast window (like slots 0 and 1).
                let window_base = cl * SCRATCH_FAST_SLOT_STRIDE;
                let slot_stride =
                    (u64::from(K_DRAW_ARGS_REGION_BYTES) + SCRATCH_TRASH_WRITE_BYTES + 255) & !255;
                let mut batches: Vec<Vec<ScratchSlotAlloc>> = Vec::new();
                let mut batch: Vec<ScratchSlotAlloc> = Vec::new();
                barrier.wait();
                for draw in 0..40u32 {
                    if batch.len() == 32 {
                        batches.push(std::mem::take(&mut batch));
                    }
                    let slot = batch.len() as u32;
                    let used_idx = u64::from(1 + draw % 3) * 12;
                    let used_vtx = u64::from(1 + draw % 4) * 32;
                    let alloc = try_alloc_scratch_windowed(
                        &batch,
                        &[],
                        slot,
                        window_base,
                        SCRATCH_FAST_SLOT_STRIDE,
                        slot_stride,
                        total,
                        used_idx,
                        idx_region,
                        used_vtx,
                        true,
                        false,
                        0,
                    )
                    .expect("window should fit 32 packed items");
                    assert_eq!(alloc.base_offset, window_base + u64::from(slot) * slot_stride);
                    batch.push(alloc);
                }
                batches.push(batch);
                // Owner generation isolation: reset bumps generation, foreign CL
                // owners are never active for this CL.
                let gen_before = 1u64;
                let gen_after = 2u64;
                assert!(scratch_owner_active(cl, gen_before, cl, gen_before));
                assert!(!scratch_owner_active(1 - cl, gen_before, cl, gen_before));
                assert!(!scratch_owner_active(cl, gen_before, cl, gen_after));
                assert!(scratch_owner_should_seal(cl, gen_before, 0, cl, gen_before));
                assert!(!scratch_owner_should_seal(cl, gen_before, 0, cl, gen_after));
                batches
            }));
        }
        let mut per_cl: Vec<Vec<Vec<ScratchSlotAlloc>>> = Vec::new();
        for h in handles {
            per_cl.push(h.join().expect("parallel CL recording thread"));
        }
        // Cross-CL allocations never conflict (all batches).
        for a in per_cl[0].iter().flatten() {
            for b in per_cl[1].iter().flatten() {
                assert!(
                    !a.conflicts_with(b),
                    "cross-CL scratch conflict: {:?} vs {:?}",
                    a,
                    b
                );
            }
        }
        // Intra-batch allocations are disjoint too.
        for batches in &per_cl {
            assert_eq!(batches.len(), 2);
            for inv in batches {
                assert_eq!(inv.len(), if inv.len() == 32 { 32 } else { 8 });
                for i in 0..inv.len() {
                    for j in (i + 1)..inv.len() {
                        assert!(!inv[i].conflicts_with(&inv[j]));
                    }
                }
            }
        }
    }

    #[test]
    fn scratch_pool_mb_parser_defaults_clamps_and_override() {
        let _g = crate::logic::SCRATCH_POOL_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // <= 6 GiB or unknown -> 96 MiB; > 6 GiB -> 128 MiB.
        assert_eq!(default_scratch_pool_mb(None), 96);
        assert_eq!(default_scratch_pool_mb(Some(0)), 96);
        assert_eq!(default_scratch_pool_mb(Some(6 << 30)), 96);
        assert_eq!(default_scratch_pool_mb(Some((6 << 30) + 1)), 128);
        assert_eq!(default_scratch_pool_mb(Some(24 << 30)), 128);
        // off / 0 / false / auto / invalid -> VRAM default.
        for raw in ["", "  ", "off", "OFF", "false", "0", "auto", "abc", "-1"] {
            assert_eq!(scratch_pool_mb_from_env(Some(raw), None), 96, "raw={raw}");
            assert_eq!(
                scratch_pool_mb_from_env(Some(raw), Some(24 << 30)),
                128,
                "raw={raw}"
            );
        }
        // Numeric override clamped to [72, 512].
        assert_eq!(scratch_pool_mb_from_env(Some("96"), Some(24 << 30)), 96);
        assert_eq!(scratch_pool_mb_from_env(Some(" 128 "), None), 128);
        assert_eq!(scratch_pool_mb_from_env(Some("10"), None), 72);
        assert_eq!(scratch_pool_mb_from_env(Some("9999"), None), 512);
        assert_eq!(scratch_pool_mb_from_env(Some("72"), None), 72);

        set_scratch_pool_mb_override(Some(128));
        assert_eq!(effective_scratch_pool_mb(None), 128);
        set_scratch_pool_mb_override(Some(10));
        assert_eq!(effective_scratch_pool_mb(None), 72);
        set_scratch_pool_mb_override(Some(999));
        assert_eq!(effective_scratch_pool_mb(None), 512);
        set_scratch_pool_mb_override(None);
        if std::env::var("MESH_HYBRID_SCRATCH_MB").is_err() {
            assert_eq!(effective_scratch_pool_mb(None), 96);
            assert_eq!(effective_scratch_pool_mb(Some(24 << 30)), 128);
        }
    }

    #[test]
    fn scratch_pool_geometry_96_and_72_mib() {
        let total96 = scratch_pool_total_bytes(96);
        let total128 = scratch_pool_total_bytes(128);
        let total72 = scratch_pool_total_bytes(72);
        assert_eq!(total96, 96 << 20);
        assert_eq!(total128, 128 << 20);
        assert_eq!(scratch_pool_fast_slot_count(total96), 12);
        assert_eq!(scratch_pool_fast_slot_count(total128), 12);
        assert_eq!(scratch_pool_fast_slot_count(total72), 6);
        assert!(scratch_pool_base_max(total128) > 0);
        let base_max96 = scratch_pool_base_max(total96);
        assert_eq!(base_max96, total96 - SCRATCH_ITEM_MAX_REL);
        let last_base = (scratch_pool_fast_slot_count(total96) as u64 - 1) * SCRATCH_FAST_SLOT_STRIDE;
        assert_eq!(last_base, 44 << 20);
        assert!(last_base + SCRATCH_FAST_SLOT_STRIDE <= u64::from(K_SCRATCH_CAP));
        assert_eq!(SCRATCH_FAST_ZONE_BYTES, u64::from(K_SCRATCH_CAP));
        assert!(u64::from(mh_dxil::meta::K_SCRATCH_TOTAL) <= total96);
        assert_eq!(scratch_pool_candidates_mb(512), vec![512, 128, 96, 72]);
        assert_eq!(scratch_pool_candidates_mb(128), vec![128, 96, 72]);
        assert_eq!(scratch_pool_candidates_mb(96), vec![96, 72]);
        assert_eq!(scratch_pool_candidates_mb(72), vec![72]);
        assert_eq!(scratch_pool_candidates_mb(10), vec![72]);
        assert_eq!(scratch_pool_candidates_mb(9999), vec![512, 128, 96, 72]);
    }

    #[test]
    fn scratch_arena_48mib_bounds_and_extra_params_record() {
        let total = scratch_pool_total_bytes(96);
        let cap = u64::from(K_SCRATCH_CAP);
        let slot11_base = 11 * SCRATCH_FAST_SLOT_STRIDE;
        assert_eq!(slot11_base, 44 << 20);
        let a = try_alloc_scratch_at_base(
            &[], &[], 11, slot11_base, total, 4 << 20, 0, 0, true, true, 0,
        )
        .expect("slot 11 at 44 MiB must fit the 48 MiB arena");
        assert_eq!(a.idx_lo, 44 << 20);
        assert_eq!(a.idx_hi, cap);
        assert_eq!(a.extra_lo, a.base_offset + u64::from(K_DRAW_ARGS_OFFSET));
        assert_eq!(a.extra_hi - a.extra_lo, u64::from(K_DRAW_ARGS_REGION_BYTES));
        let params = u64::from(mh_dxil::meta::K_EMU_VS_PARAMS_OFFSET);
        assert!(a.extra_lo <= a.base_offset + params);
        assert!(a.extra_hi >= a.base_offset + params + 32);
        assert!(try_alloc_scratch_at_base(
            &[], &[], 11, slot11_base, total, (4 << 20) + 256, 0, 0, true, true, 0,
        ).is_none());
        assert!(try_alloc_scratch_at_base(
            &[], &[], 0, cap, total, 256, 0, 0, true, true, 0,
        ).is_none());
        assert!(try_alloc_scratch_at_base(
            &[], &[], 0, 40 << 20, total, 4096, 8 << 20, 1, false, false, 0,
        ).is_none());
        assert!(try_alloc_scratch_at_base(
            &[], &[], 0, 40 << 20, total, 4096, 7 << 20, 1 << 20, false, false, 0,
        ).is_some());
        assert!(find_free_scratch_base(
            &[], &[], &[], 45 << 20, total - SCRATCH_ITEM_MAX_REL, total,
            4 << 20, 0, 0, true, true, 0,
        ).is_none());
    }

    #[test]
    fn fast_seq_allocator_empty_step_separation_and_window_exhaustion() {
        let total = scratch_pool_total_bytes(96);
        let window_base = 3 * SCRATCH_FAST_SLOT_STRIDE;
        let window_size = SCRATCH_FAST_SLOT_STRIDE;
        let used_idx = 512u64 << 10;
        let first = try_alloc_scratch_fast_seq(
            &[], 3, window_base, window_size, total, used_idx, 1 << 20, 0, true, true, 0,
        )
        .expect("empty window");
        assert_eq!(first.base_offset, window_base);
        let mut pending = vec![first];
        let mut prev = first;
        for i in 1..8u32 {
            let a = try_alloc_scratch_fast_seq(
                &pending, 3, window_base, window_size, total, used_idx, 1 << 20, 0, true, true, 0,
            )
            .expect("sequential fast item should fit");
            assert_eq!(a.base_offset, window_base + u64::from(i) * used_idx);
            assert!(!a.conflicts_with(&prev));
            pending.push(a);
            prev = a;
        }
        assert_eq!(prev.idx_hi, window_base + window_size);
        assert!(try_alloc_scratch_fast_seq(
            &pending, 3, window_base, window_size, total, used_idx, 1 << 20, 0, true, true, 0,
        ).is_none());
        let tiny = try_alloc_scratch_fast_seq(
            &[], 3, window_base, window_size, total, 256, 0, 0, true, false, 0,
        ).unwrap();
        let tiny2 = try_alloc_scratch_fast_seq(
            &[tiny], 3, window_base, window_size, total, 256, 0, 0, true, false, 0,
        ).unwrap();
        assert_eq!(tiny2.base_offset, window_base + 65_792);
        assert!(!tiny.conflicts_with(&tiny2));
    }

    #[test]
    fn fusion_batch_32_small_fast_items_pack_in_4mib_window_and_33rd_is_batch_full() {
        let total = scratch_pool_total_bytes(96);
        let win_base = 2 * SCRATCH_FAST_SLOT_STRIDE;
        let win_size = SCRATCH_FAST_SLOT_STRIDE;
        let used_idx = 48u64 << 10;
        let step = (u64::from(K_DRAW_ARGS_REGION_BYTES) + SCRATCH_TRASH_WRITE_BYTES + 255) & !255;
        let mut pending: Vec<ScratchSlotAlloc> = Vec::with_capacity(SCRATCH_FUSION_BATCH_CAP as usize);
        for i in 0..SCRATCH_FUSION_BATCH_CAP {
            assert!(!scratch_batch_full(pending.len(), SCRATCH_FUSION_BATCH_CAP));
            let a = try_alloc_scratch_fast_seq(
                &pending, 2, win_base, win_size, total, used_idx, used_idx, 0, true, true, 0,
            )
            .unwrap();
            assert_eq!(a.base_offset, win_base + u64::from(i) * step);
            pending.push(a);
        }
        assert_eq!(pending.len(), 32);
        assert!(scratch_batch_full(pending.len(), SCRATCH_FUSION_BATCH_CAP));
    }

    #[test]
    fn fusion_batch_32_large_items_overflow_fast_window_to_fallback_without_clamped() {
        let total = scratch_pool_total_bytes(96);
        let win_base = 0u64;
        let win_size = SCRATCH_FAST_SLOT_STRIDE;
        let used_idx = 512u64 << 10;
        let probe = try_alloc_scratch_at_base(
            &[], &[], 0, win_base, total, win_size, used_idx, 0, true, true, 0,
        ).unwrap();
        let mut pending: Vec<ScratchSlotAlloc> = Vec::with_capacity(SCRATCH_FUSION_BATCH_CAP as usize);
        let mut fallback_count = 0usize;
        let max_base = scratch_pool_base_max(total);
        for i in 0..SCRATCH_FUSION_BATCH_CAP {
            let alloc = try_alloc_scratch_fast_seq(
                &pending, 0, win_base, win_size, total, used_idx, used_idx, 0, true, true, 0,
            )
            .unwrap_or_else(|| {
                fallback_count += 1;
                try_alloc_scratch_fallback_seq(
                    &pending, i, win_base + win_size, max_base, total, used_idx, used_idx, 0, true, true, 0,
                ).unwrap()
            });
            if fallback_count > 0 {
                assert!(!alloc.conflicts_with(&probe));
            }
            pending.push(alloc);
        }
        assert_eq!(pending.len(), 32);
        assert!(fallback_count >= 24);
        crate::engine::debug_reset_scratch_stats();
        assert_eq!(crate::engine::debug_scratch_clamped(), 0);
    }

    #[test]
    fn full_fast_window_obstacle_routes_large_item_to_fallback_base() {
        let total = scratch_pool_total_bytes(96);
        let probe = try_alloc_scratch_at_base(
            &[], &[], 0, 0, total, SCRATCH_FAST_SLOT_STRIDE, 0, 0, true, true, 0,
        ).unwrap();
        let obstacles_live: Vec<_> = probe.live_ranges().into_iter().filter(|&(lo, hi)| lo < hi).collect();
        let obstacles_trash = vec![probe.trash_range()];
        let used = 6u64 << 20;
        let base = find_free_scratch_base(
            &obstacles_live, &obstacles_trash, &[], 0,
            scratch_pool_base_max(total), total, used, used, 0, true, true, 0,
        ).unwrap();
        assert!(base >= SCRATCH_FAST_SLOT_STRIDE);
        let alloc = make_scratch_alloc(1, base, total, used, used, 0, true, true, 0).unwrap();
        assert!(!alloc.conflicts_with(&probe));
    }

}

// ---------------------------------------------------------------------------
// Barrier Fusion & multi-slot scratch ring allocator (Hito 5A Fase 2)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) static SCRATCH_POOL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Parses `MESH_HYBRID_BARRIER_FUSION` (`auto`/`on`/`1` -> `true`, `off`/`0`/`false` -> `false`).
pub fn barrier_fusion_enabled_from_env(val: Option<&str>) -> bool {
    match val {
        None => true,
        Some(raw) => {
            let t = raw.trim();
            !(t.eq_ignore_ascii_case("off") || t == "0" || t.eq_ignore_ascii_case("false"))
        }
    }
}

/// Disjoint byte ranges allocated inside the contiguous multi-slot scratch ring
/// for a single deferred compute/graphics dispatch pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScratchSlotAlloc {
    pub slot: u32,
    pub base_offset: u64,
    pub idx_lo: u64,
    pub idx_hi: u64,
    pub vtx_lo: u64,
    pub vtx_hi: u64,
    /// Draw-args region written by this item relative to its base:
    /// `[base + K_DRAW_ARGS_OFFSET, +20)` for non-compacted FALLBACK items and
    /// the full reserved `K_DRAW_ARGS_REGION_BYTES` (covers per-group
    /// `DRAW_INDEXED` args, `K_INDIRECT_COUNT_OFFSET` and the shared
    /// `K_EMU_VS_PARAMS_OFFSET` VS params record) for compacted or index-only
    /// variants.
    pub extra_lo: u64,
    pub extra_hi: u64,
    /// Write-only degenerate sandbox base `base + K_TRASH_OFFSET`. The shader
    /// only issues degenerate `rawBufferStore` writes (<=12 bytes, at most 16 B
    /// with alignment) at that constant address; the remaining 1 MiB gap before
    /// `K_AS_HEADER_OFFSET` is layout reserve, never written. Tracking the real
    /// write footprint keeps the fallback zone capacity intact while still
    /// isolating it from other items' live ranges. Trash may overlap other
    /// items' trash, but never any live range.
    pub trash_lo: u64,
    pub trash_hi: u64,
}

/// Actual live footprint of degenerate stores redirected to `K_TRASH_OFFSET`
/// by the converted shaders: `max(16, vertex_bytes)` rounded up to 16 bytes.
/// After the MS lowering change, out-of-range/partial `storeVertexOutput`
/// stores add `boff`/`base_off`/`moff` to `TRASH`, so the written window can
/// reach up to `vertex_bytes` past `K_TRASH_OFFSET` (the remainder of the
/// 1 MiB gap before `K_AS_HEADER_OFFSET` is never written).
#[inline]
pub const fn scratch_trash_write_len(vertex_bytes: u64) -> u64 {
    let need = if vertex_bytes > SCRATCH_TRASH_WRITE_BYTES {
        vertex_bytes
    } else {
        SCRATCH_TRASH_WRITE_BYTES
    };
    need.saturating_add(15) & !15
}

/// Minimum trash write footprint (indices/vertex-less FAST variants, <=12 B
/// degenerate index stores padded to 16 B).
pub const SCRATCH_TRASH_WRITE_BYTES: u64 = 16;

impl ScratchSlotAlloc {
    /// Live (read/written with real semantics) byte ranges of this item.
    #[inline]
    pub const fn live_ranges(&self) -> [(u64, u64); 3] {
        [
            (self.idx_lo, self.idx_hi),
            (self.vtx_lo, self.vtx_hi),
            (self.extra_lo, self.extra_hi),
        ]
    }

    /// Write-only trash sandbox of this item (0,0 when absent).
    #[inline]
    pub const fn trash_range(&self) -> (u64, u64) {
        (self.trash_lo, self.trash_hi)
    }

    /// True when `self` and `other` cannot coexist without corrupting live data:
    /// live-vs-live, live-vs-trash and trash-vs-live conflict; trash-vs-trash
    /// overlap is explicitly allowed (both are write-only garbage sinks).
    pub fn conflicts_with(&self, other: &ScratchSlotAlloc) -> bool {
        let a_live = self.live_ranges();
        let b_live = other.live_ranges();
        for &(alo, ahi) in &a_live {
            if alo >= ahi {
                continue;
            }
            for &(blo, bhi) in &b_live {
                if ranges_overlap(alo, ahi, blo, bhi) {
                    return true;
                }
            }
            let (tlo, thi) = other.trash_range();
            if ranges_overlap(alo, ahi, tlo, thi) {
                return true;
            }
        }
        let (atlo, athi) = self.trash_range();
        if atlo < athi {
            for &(blo, bhi) in &b_live {
                if ranges_overlap(atlo, athi, blo, bhi) {
                    return true;
                }
            }
        }
        false
    }
}

/// Highest byte offset relative to an item base reached by any non-AS variant
/// (draw-args region + trash region). Bases must satisfy
/// `base + SCRATCH_ITEM_MAX_REL <= total_scratch_bytes`.
pub const SCRATCH_ITEM_MAX_REL: u64 =
    K_TRASH_OFFSET as u64 + K_TRASH_REGION_BYTES as u64;

/// Fast / compacted scratch base-offset zone: 12 slots of 4 MiB
/// (`[0, 48 MiB) == [0, K_SCRATCH_CAP)`).
pub const SCRATCH_FAST_SLOT_STRIDE: u64 = 4 << 20;
pub const SCRATCH_FAST_SLOTS: u32 = 12;
pub const SCRATCH_FAST_ZONE_BYTES: u64 = SCRATCH_FAST_SLOT_STRIDE * SCRATCH_FAST_SLOTS as u64;

/// Maximum number of deferred fusion items collected in one batch. This is
/// the v0.10.8 batch admission cap (32) and is intentionally independent from
/// the physical FAST slot count (12): multiple small FAST items pack
/// sequentially inside a single owned 4 MiB window; once a window fills, the
/// extra items route to fallback/large bases instead of truncating.
pub const SCRATCH_FUSION_BATCH_CAP: u32 = 32;

// ---------------------------------------------------------------------------
// Scratch pool sizing (`MESH_HYBRID_SCRATCH_MB`)
// ---------------------------------------------------------------------------

/// Default shared scratch pool on GPUs with <= 6 GiB dedicated VRAM or when
/// dedicated VRAM is unknown.
pub const SCRATCH_POOL_MB_DEFAULT_LOW_VRAM: u32 = 96;
/// Default shared scratch pool on GPUs with > 6 GiB dedicated VRAM.
pub const SCRATCH_POOL_MB_DEFAULT_HIGH_VRAM: u32 = 128;
/// Configurable lower bound accepted for `MESH_HYBRID_SCRATCH_MB` (clamped).
pub const SCRATCH_POOL_MB_MIN: u32 = 72;
/// Configurable upper bound accepted for `MESH_HYBRID_SCRATCH_MB` (clamped).
pub const SCRATCH_POOL_MB_MAX: u32 = 512;
/// Threshold above which the default scratch pool grows to 128 MiB.
pub const SCRATCH_VRAM_HIGH_THRESHOLD_BYTES: u64 = 6 << 30;

/// Default pool size in MiB for a given dedicated-VRAM budget (bytes).
/// `<= 6 GiB` or unknown selects the conservative 96 MiB default; larger
/// adapters select 128 MiB. Never reserves ~339 MiB by default.
pub const fn default_scratch_pool_mb(dedicated_vram_bytes: Option<u64>) -> u32 {
    match dedicated_vram_bytes {
        Some(v) if v > SCRATCH_VRAM_HIGH_THRESHOLD_BYTES => SCRATCH_POOL_MB_DEFAULT_HIGH_VRAM,
        _ => SCRATCH_POOL_MB_DEFAULT_LOW_VRAM,
    }
}

/// Pure parser for `MESH_HYBRID_SCRATCH_MB`:
/// - absent / empty / `off` / `false` / `0` / non-numeric -> VRAM default;
/// - numeric -> clamped to `[SCRATCH_POOL_MB_MIN, SCRATCH_POOL_MB_MAX]`.
pub fn scratch_pool_mb_from_env(value: Option<&str>, dedicated_vram_bytes: Option<u64>) -> u32 {
    let default = default_scratch_pool_mb(dedicated_vram_bytes);
    let Some(raw) = value else {
        return default;
    };
    let t = raw.trim();
    if t.is_empty()
        || t == "0"
        || t.eq_ignore_ascii_case("off")
        || t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("auto")
    {
        return default;
    }
    match t.parse::<u32>() {
        Ok(mb) => mb.clamp(SCRATCH_POOL_MB_MIN, SCRATCH_POOL_MB_MAX),
        Err(_) => default,
    }
}

static SCRATCH_POOL_MB_OVERRIDE: AtomicI32 = AtomicI32::new(-1);

/// Test/diagnostic override for the scratch pool size in MiB (`None` = env /
/// VRAM default; `Some(mb)` is clamped to `[72, 512]`).
pub fn set_scratch_pool_mb_override(value: Option<u32>) {
    let stored = match value {
        None => -1,
        Some(mb) => mb.clamp(SCRATCH_POOL_MB_MIN, SCRATCH_POOL_MB_MAX) as i32,
    };
    SCRATCH_POOL_MB_OVERRIDE.store(stored, Ordering::Release);
}

/// Effective scratch pool size in MiB (override > env > VRAM default).
pub fn effective_scratch_pool_mb(dedicated_vram_bytes: Option<u64>) -> u32 {
    let ov = SCRATCH_POOL_MB_OVERRIDE.load(Ordering::Acquire);
    if ov > 0 {
        return ov as u32;
    }
    let env = std::env::var("MESH_HYBRID_SCRATCH_MB").ok();
    scratch_pool_mb_from_env(env.as_deref(), dedicated_vram_bytes)
}

/// Converts a pool size in MiB to bytes.
#[inline]
pub const fn scratch_pool_total_bytes(pool_mb: u32) -> u64 {
    (pool_mb as u64) << 20
}

/// Descending, deduplicated create-buffer fallback candidates for a requested
/// pool size in MiB, all `>= SCRATCH_POOL_MB_MIN` and therefore `>=
/// K_SCRATCH_TOTAL`.
pub fn scratch_pool_candidates_mb(requested_mb: u32) -> Vec<u32> {
    let req = requested_mb.clamp(SCRATCH_POOL_MB_MIN, SCRATCH_POOL_MB_MAX);
    let mut out = Vec::with_capacity(4);
    out.push(req);
    for mb in [128u32, 96, 72] {
        if mb < req && mb >= SCRATCH_POOL_MB_MIN {
            out.push(mb);
        }
    }
    out
}

/// Maximum non-AS item base for a scratch pool total.
#[inline]
pub const fn scratch_pool_base_max(total_scratch_bytes: u64) -> u64 {
    total_scratch_bytes.saturating_sub(SCRATCH_ITEM_MAX_REL)
}

/// Number of usable 4 MiB FAST slots for a scratch pool total: each slot base
/// `slot * STRIDE` must satisfy `base + STRIDE <= K_SCRATCH_CAP` and
/// `base <= base_max`.
pub fn scratch_pool_fast_slot_count(total_scratch_bytes: u64) -> u32 {
    if total_scratch_bytes < SCRATCH_ITEM_MAX_REL || SCRATCH_FAST_SLOT_STRIDE == 0 {
        return 0;
    }
    let base_max = scratch_pool_base_max(total_scratch_bytes);
    let by_base_max = base_max / SCRATCH_FAST_SLOT_STRIDE + 1;
    let by_arena = u64::from(K_SCRATCH_CAP) / SCRATCH_FAST_SLOT_STRIDE;
    let n = by_base_max.min(by_arena).min(u64::from(SCRATCH_FAST_SLOTS));
    n as u32
}

#[inline]
const fn ranges_overlap(a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> bool {
    a_lo < a_hi && b_lo < b_hi && a_lo < b_hi && b_lo < a_hi
}

/// Live draw-args bytes reserved at `K_DRAW_ARGS_OFFSET`:
/// non-compacted FALLBACK items write a single 20-byte `DRAW_INDEXED` arg
/// block; compacted items may write up to `K_MAX_FAST_GROUPS` records plus the
/// reserved indirect count word, and `index_only` variants (FAST DIRECT /
/// COMPACTED / R32_LEGACY) also publish the shared 32-byte VS params record at
/// `K_EMU_VS_PARAMS_OFFSET`, so both reserve the whole 64 KiB region.
#[inline]
const fn scratch_extra_bytes(compacted: bool, index_only: bool) -> u64 {
    if compacted || index_only {
        K_DRAW_ARGS_REGION_BYTES as u64
    } else {
        K_INDIRECT_DRAW_ARG_STRIDE as u64
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn make_scratch_alloc(
    slot: u32,
    base: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    if used_idx_bytes == 0 || !base.is_multiple_of(256) {
        return None;
    }
    // Arena rule: index/vertex data must live strictly inside `[0, K_SCRATCH_CAP)`
    // so draw-args (`base + K_DRAW_ARGS_OFFSET >= 48 MiB`) and trash
    // (`base + K_TRASH_OFFSET`) never overlap the item's own data or another
    // item's data at higher bases.
    if used_idx_bytes > u64::from(K_SCRATCH_CAP) {
        return None;
    }
    if index_only {
        if base.checked_add(used_idx_bytes)? > u64::from(K_SCRATCH_CAP) {
            return None;
        }
    } else {
        if used_idx_bytes > idx_region {
            return None;
        }
        if idx_region.saturating_add(used_vtx_bytes) > u64::from(K_SCRATCH_CAP) {
            return None;
        }
        if base
            .checked_add(idx_region)?
            .checked_add(used_vtx_bytes)?
            > u64::from(K_SCRATCH_CAP)
        {
            return None;
        }
    }
    let idx_lo = base;
    let idx_hi = base.checked_add(used_idx_bytes)?;
    let (vtx_lo, vtx_hi) = if index_only || used_vtx_bytes == 0 {
        (0, 0)
    } else {
        let vlo = base.checked_add(idx_region)?;
        let vhi = vlo.checked_add(used_vtx_bytes)?;
        if vhi > u64::from(K_SCRATCH_CAP) {
            return None;
        }
        (vlo, vhi)
    };
    let extra_len = scratch_extra_bytes(compacted, index_only);
    if extra_len > u64::from(K_DRAW_ARGS_REGION_BYTES) {
        return None;
    }
    let extra_lo = base.checked_add(u64::from(K_DRAW_ARGS_OFFSET))?;
    let extra_hi = extra_lo.checked_add(extra_len)?;
    let trash_len = scratch_trash_write_len(vertex_bytes);
    if trash_len > u64::from(K_TRASH_REGION_BYTES) {
        return None;
    }
    let trash_lo = base.checked_add(u64::from(K_TRASH_OFFSET))?;
    let trash_hi = trash_lo.checked_add(trash_len)?;
    if base.checked_add(SCRATCH_ITEM_MAX_REL)? > total_scratch_bytes {
        return None;
    }
    Some(ScratchSlotAlloc {
        slot,
        base_offset: base,
        idx_lo,
        idx_hi,
        vtx_lo,
        vtx_hi,
        extra_lo,
        extra_hi,
        trash_lo,
        trash_hi,
    })
}

fn collect_obstacles(
    allocs: &[ScratchSlotAlloc],
    live_out: &mut Vec<(u64, u64)>,
    trash_out: &mut Vec<(u64, u64)>,
    bases_out: &mut Vec<u64>,
) {
    for a in allocs {
        for &(lo, hi) in &a.live_ranges() {
            if lo < hi {
                live_out.push((lo, hi));
            }
        }
        let (tlo, thi) = a.trash_range();
        if tlo < thi {
            trash_out.push((tlo, thi));
        }
        bases_out.push(a.base_offset);
    }
}

/// Attempts to reserve the next slot in the contiguous scratch ring, verifying
/// that live ranges do not overlap other items' live/trash ranges and that the
/// trash sandbox never overlaps other items' live ranges. Trash-vs-trash
/// overlap is allowed.
#[allow(clippy::too_many_arguments)]
pub fn try_alloc_scratch_slot(
    existing: &[ScratchSlotAlloc],
    max_slots: u32,
    slot_stride: u64,
    total_scratch_bytes: u64,
    scratch_layout_total: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    let slot = existing.len() as u32;
    if slot >= max_slots || used_idx_bytes == 0 {
        return None;
    }
    let mut obstacles_live = Vec::new();
    let mut obstacles_trash = Vec::new();
    let mut forbidden_bases = Vec::new();
    collect_obstacles(
        existing,
        &mut obstacles_live,
        &mut obstacles_trash,
        &mut forbidden_bases,
    );
    let base = if index_only {
        // Pack FAST (index-only) slots tightly and cap batch working set to ~2 MiB
        // so the generated index buffers stay resident in integrated-GPU L2 cache.
        const BARRIER_FUSION_FAST_L2_BUDGET: u64 = 2 << 20;
        let start = existing
            .last()
            .map_or(0, |e| e.idx_hi.saturating_add(255) & !255);
        let max_b = BARRIER_FUSION_FAST_L2_BUDGET.saturating_sub(used_idx_bytes);
        find_free_scratch_base(
            &obstacles_live,
            &obstacles_trash,
            &forbidden_bases,
            start,
            max_b,
            total_scratch_bytes,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            index_only,
            compacted,
            vertex_bytes,
        )?
    } else {
        if used_idx_bytes > slot_stride {
            return None;
        }
        let b = u64::from(slot).checked_mul(slot_stride)?;
        if b.checked_add(scratch_layout_total)? > total_scratch_bytes {
            return None;
        }
        b
    };
    let alloc = make_scratch_alloc(
        slot,
        base,
        total_scratch_bytes,
        used_idx_bytes,
        idx_region,
        used_vtx_bytes,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    if existing.iter().any(|e| alloc.conflicts_with(e)) {
        return None;
    }
    Some(alloc)
}

/// Allocates one item inside a CL-owned base window
/// `[window_base, window_base + window_size)`:
/// - `index_only = true` (FAST/compacted): packs tightly from `window_base`
///   (`rel` in `[0, window_size)`, typically the 2 MiB slot window).
/// - `index_only = false` (FALLBACK): uses `slot * slot_stride` relative to
///   `window_base` (dynamic stride packing inside the CL window).
///
/// Checks overlap of idx/vtx/draw-args/trash ranges against `existing` (own
/// pending batch) and `foreign` (other CLs' active allocations).
#[allow(clippy::too_many_arguments)]
pub fn try_alloc_scratch_windowed(
    existing: &[ScratchSlotAlloc],
    foreign: &[ScratchSlotAlloc],
    slot: u32,
    window_base: u64,
    window_size: u64,
    slot_stride: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    if used_idx_bytes == 0 || window_size == 0 || !window_base.is_multiple_of(256) {
        return None;
    }
    let base = if index_only {
        if used_idx_bytes > window_size {
            return None;
        }
        let mut obstacles_live = Vec::new();
        let mut obstacles_trash = Vec::new();
        let mut forbidden_bases = Vec::new();
        collect_obstacles(
            existing,
            &mut obstacles_live,
            &mut obstacles_trash,
            &mut forbidden_bases,
        );
        let start = existing.last().map_or(window_base, |e| {
            e.idx_hi.saturating_add(255) & !255
        });
        let start = start.max(window_base);
        let max_base = window_base
            .checked_add(window_size)?
            .checked_sub(used_idx_bytes)?;
        find_free_scratch_base(
            &obstacles_live,
            &obstacles_trash,
            &forbidden_bases,
            start,
            max_base,
            total_scratch_bytes,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            index_only,
            compacted,
            vertex_bytes,
        )?
    } else {
        let rel = u64::from(existing.len() as u32).checked_mul(slot_stride)?;
        if rel >= window_size || rel.saturating_add(used_idx_bytes) > window_size {
            return None;
        }
        window_base.checked_add(rel)?
    };
    let alloc = make_scratch_alloc(
        slot,
        base,
        total_scratch_bytes,
        used_idx_bytes,
        idx_region,
        used_vtx_bytes,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    if existing.iter().any(|e| alloc.conflicts_with(e))
        || foreign.iter().any(|e| alloc.conflicts_with(e))
    {
        return None;
    }
    Some(alloc)
}

/// O(1) sequential allocator for FAST (`index_only`) items inside a CL-owned
/// FAST window `[window_base, window_base + window_size)`.
///
/// - Empty `existing` (no pending allocations) returns `window_base` directly
///   without allocating or scanning intervals.
/// - Otherwise packs after the last pending allocation in this window:
///   256-byte aligned after the previous index data end and separated by
///   `K_DRAW_ARGS_REGION_BYTES + trash_write_len` (64 KiB + trash footprint)
///   so every item's live extra/trash ranges stay disjoint from the previous
///   item's extra/trash while index data remains inside `[0, K_SCRATCH_CAP)`.
/// - No heap allocations, `collect_obstacles`, sorting or Vec construction.
#[allow(clippy::too_many_arguments)]
pub fn try_alloc_scratch_fast_seq(
    existing: &[ScratchSlotAlloc],
    slot: u32,
    window_base: u64,
    window_size: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    if !index_only
        || used_idx_bytes == 0
        || window_size == 0
        || !window_base.is_multiple_of(256)
    {
        return None;
    }
    let win_end = window_base.checked_add(window_size)?;
    let trash_len = scratch_trash_write_len(vertex_bytes);
    let prev = existing
        .iter()
        .rev()
        .find(|a| a.base_offset >= window_base && a.base_offset < win_end);
    let candidate = match prev {
        None => window_base,
        Some(prev) => {
            let sep = prev
                .base_offset
                .checked_add(u64::from(K_DRAW_ARGS_REGION_BYTES))?
                .checked_add(trash_len)?;
            let after_data = prev.idx_hi;
            let raw = after_data.max(sep).max(window_base);
            align_up_256(raw)?
        }
    };
    let data_end = candidate.checked_add(used_idx_bytes)?;
    if data_end > win_end || data_end > u64::from(K_SCRATCH_CAP) {
        return None;
    }
    let alloc = make_scratch_alloc(
        slot,
        candidate,
        total_scratch_bytes,
        used_idx_bytes,
        idx_region,
        used_vtx_bytes,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    if let Some(prev) = prev {
        if alloc.conflicts_with(prev) {
            return None;
        }
    }
    Some(alloc)
}

/// O(1)-amortized sequential fallback/large base allocator for a CL's pending
/// batch: computes a 256-byte-aligned base strictly after every pending
/// item's data/extra/trash ranges and >= `start_base`, then validates the
/// arena/item-tail bounds. No heap allocations, interval collection or sorting.
///
/// Used when a FAST item does not fit the owned 4 MiB window so overflow items
/// pack sequentially into the shared 48 MiB data arena without scaling work
/// with batch size (only a tiny fixed scan over the <=32 pending items).
#[allow(clippy::too_many_arguments)]
pub fn try_alloc_scratch_fallback_seq(
    existing: &[ScratchSlotAlloc],
    slot: u32,
    start_base: u64,
    max_base: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    if used_idx_bytes == 0 {
        return None;
    }
    let draw_args_off = u64::from(K_DRAW_ARGS_OFFSET);
    let mut need = start_base;
    for a in existing {
        need = need
            .max(a.idx_hi)
            .max(a.vtx_hi)
            .max(a.extra_hi.saturating_sub(draw_args_off))
            .max(a.trash_hi.saturating_sub(draw_args_off));
    }
    let candidate = align_up_256(need)?;
    if candidate > max_base {
        return None;
    }
    let alloc = make_scratch_alloc(
        slot,
        candidate,
        total_scratch_bytes,
        used_idx_bytes,
        idx_region,
        used_vtx_bytes,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    Some(alloc)
}

/// Validates one item at an explicit absolute base offset against own pending
/// allocations (`existing`) and foreign CL allocations (`foreign`).
#[allow(clippy::too_many_arguments)]
pub fn try_alloc_scratch_at_base(
    existing: &[ScratchSlotAlloc],
    foreign: &[ScratchSlotAlloc],
    slot: u32,
    base_offset: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    let alloc = make_scratch_alloc(
        slot,
        base_offset,
        total_scratch_bytes,
        used_idx_bytes,
        idx_region,
        used_vtx_bytes,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    if existing.iter().any(|e| alloc.conflicts_with(e))
        || foreign.iter().any(|e| alloc.conflicts_with(e))
    {
        return None;
    }
    Some(alloc)
}

/// Scratch owner identity/epoch predicates shared by engine and unit tests.
#[inline]
pub const fn scratch_owner_active(
    owner_cl: u64,
    owner_gen: u64,
    cl: u64,
    gen: u64,
) -> bool {
    owner_cl == cl && owner_gen == gen
}

#[inline]
pub const fn scratch_owner_should_seal(
    owner_cl: u64,
    owner_gen: u64,
    fence: u64,
    cl: u64,
    gen: u64,
) -> bool {
    owner_cl == cl && owner_gen == gen && fence == 0
}

#[inline]
pub const fn scratch_owner_should_drain(fence: u64, completed: u64) -> bool {
    fence != 0 && fence <= completed
}

#[inline]
pub const fn scratch_owner_should_release_unsubmitted(
    owner_cl: u64,
    fence: u64,
    cl: u64,
) -> bool {
    owner_cl == cl && fence == 0
}

/// Fusion batch admission cap: a CL never accumulates an unbounded pending
/// fusion batch. The cap is [`SCRATCH_FUSION_BATCH_CAP`] (32), independent
/// from the physical FAST slot count (12) so a batch can pack many small FAST
/// items into one owned 4 MiB window and route overflow to fallback/large.
#[inline]
pub const fn scratch_batch_full(pending_len: usize, fusion_batch_cap: u32) -> bool {
    let cap = if fusion_batch_cap == 0 {
        1
    } else {
        fusion_batch_cap as usize
    };
    pending_len >= cap
}

#[inline]
fn align_up_256(x: u64) -> Option<u64> {
    x.checked_add(255).map(|v| v & !255)
}

/// Pure O(M log M) search for the first 256-byte-aligned fallback base in
/// `[start, max_base]` whose live ranges never overlap `obstacles_live` or
/// `obstacles_trash` and whose write-only trash range never overlaps
/// `obstacles_live`. Trash-vs-trash overlap is allowed by design.
///
/// Item ranges relative to `base`:
/// - index `[base, base+used_idx)`
/// - vertex `[base+idx_region, base+idx_region+used_vtx)` (when `!index_only`)
/// - draw-args `[base+K_DRAW_ARGS_OFFSET, +20)` (or the full 64 KiB region for
///   compacted items, which also covers `K_INDIRECT_COUNT_OFFSET`)
/// - trash `[base+K_TRASH_OFFSET, base+K_TRASH_OFFSET+SCRATCH_TRASH_WRITE_BYTES)`
///   (actual degenerate-store write footprint; the rest of the 1 MiB layout gap
///   before `K_AS_HEADER_OFFSET` is never written)
///
/// For an occupied interval `[lo, hi)` and item component `[B+off, B+off+len)`,
/// overlap occurs iff `lo - off - len < B < hi - off`, i.e. the inclusive
/// forbidden base interval is
/// `[max(0, lo - off - len + 1), min(max_base, hi - off - 1)]`.
/// The resulting intervals are merged and the first aligned candidate outside
/// them is returned.
#[allow(clippy::too_many_arguments)]
pub fn find_free_scratch_base(
    obstacles_live: &[(u64, u64)],
    obstacles_trash: &[(u64, u64)],
    forbidden_exact_bases: &[u64],
    start: u64,
    max_base: u64,
    total_scratch_bytes: u64,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<u64> {
    if used_idx_bytes == 0 || used_idx_bytes > u64::from(K_SCRATCH_CAP) {
        return None;
    }
    // Global item bounds: base + SCRATCH_ITEM_MAX_REL <= total and the item
    // data (index and, when present, vertex bytes) must end within the compact
    // 48 MiB data arena `[0, K_SCRATCH_CAP)`.
    if !index_only && used_idx_bytes > idx_region {
        return None;
    }
    let data_rel = if index_only {
        used_idx_bytes
    } else {
        idx_region.checked_add(used_vtx_bytes)?
    };
    if data_rel > u64::from(K_SCRATCH_CAP) {
        return None;
    }
    let arena_max = u64::from(K_SCRATCH_CAP).saturating_sub(data_rel);
    let max_base = max_base
        .min(total_scratch_bytes.saturating_sub(SCRATCH_ITEM_MAX_REL))
        .min(arena_max);
    if start > max_base {
        return None;
    }
    let trash_len = scratch_trash_write_len(vertex_bytes);
    if trash_len > u64::from(K_TRASH_REGION_BYTES) {
        return None;
    }
    let live_comps: [(u64, u64); 3] = [
        (0, used_idx_bytes),
        (
            idx_region,
            if index_only { 0 } else { used_vtx_bytes },
        ),
        (
            u64::from(K_DRAW_ARGS_OFFSET),
            scratch_extra_bytes(compacted, index_only),
        ),
    ];
    let trash_comp: (u64, u64) = (u64::from(K_TRASH_OFFSET), trash_len);
    let mut intervals: Vec<(u64, u64)> = Vec::with_capacity(
        (obstacles_live.len() + obstacles_trash.len()) * 4 + forbidden_exact_bases.len(),
    );
    let push_forbidden =
        |intervals: &mut Vec<(u64, u64)>, obs: (u64, u64), comps: &[(u64, u64)]| {
            let (lo, hi) = obs;
            if lo >= hi {
                return;
            }
            for &(off, len) in comps {
                if len == 0 {
                    continue;
                }
                let lower = lo as i128 - off as i128 - len as i128 + 1;
                let upper = hi as i128 - off as i128 - 1;
                if upper < 0 || lower > i128::from(max_base) {
                    continue;
                }
                let lo_b = lower.max(0) as u64;
                let hi_b = upper.min(i128::from(max_base)) as u64;
                if lo_b <= hi_b {
                    intervals.push((lo_b, hi_b.saturating_add(1)));
                }
            }
        };
    for &obs in obstacles_live {
        // Candidate live vs obstacle live, and candidate trash vs obstacle live.
        push_forbidden(&mut intervals, obs, &live_comps);
        push_forbidden(&mut intervals, obs, &[trash_comp]);
    }
    for &obs in obstacles_trash {
        // Candidate live vs obstacle trash. Candidate trash vs obstacle trash
        // is intentionally allowed (both are write-only sinks).
        push_forbidden(&mut intervals, obs, &live_comps);
    }
    for &b in forbidden_exact_bases {
        if b <= max_base {
            intervals.push((b, b.saturating_add(1)));
        }
    }
    intervals.sort_unstable_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                if hi > last.1 {
                    last.1 = hi;
                }
                continue;
            }
        }
        merged.push((lo, hi));
    }
    let mut candidate = align_up_256(start)?;
    for (lo, hi) in merged {
        if candidate < lo {
            break;
        }
        if candidate < hi {
            candidate = align_up_256(hi)?;
            if candidate > max_base {
                return None;
            }
        }
    }
    if candidate <= max_base {
        Some(candidate)
    } else {
        None
    }
}

/// Computes the compute-pass emission order for a fused batch.
///
/// Groups dispatches by `(mesh_group_id_or_layout_hash, cs_pso_ptr)` stably so
/// identical shaders execute back-to-back with minimal PSO switches. Falls back
/// to strict submission order `0..keys.len()` whenever any dispatch binds a
/// game UAV. Graphics (`VS`) ALWAYS executes in strict submission order.
pub fn plan_cs_emission_order(keys: &[(u64, usize)], has_game_uav: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    if has_game_uav || keys.len() <= 1 {
        return order;
    }
    let first = keys[0];
    if keys.iter().all(|&k| k == first) {
        return order;
    }
    order.sort_by_key(|&i| keys[i]);
    order
}

/// Packs exact 32-bit unsigned division magic `(shift << 20) | mul` for
/// `0 <= g <= 32767` and `1 <= d <= 65535` (over 10× `K_MAX_FAST_GROUPS = 3264`).
///
/// Proof: let `sh = floor(log2(d))` (`0..=15`), `s = 16 + sh` (`16..=31`),
/// and `m = ceil(2^s / d)` (`<= 65536`). Then `g * m <= 32767 * 65536 < 2^31`
/// (never overflows `u32`), and `g * (m * d - 2^s) < g * d <= 32767 * 2^(sh+1)
/// < 2^(16+sh) = 2^s`, so `(g.wrapping_mul(m) >> s) == g / d` for every
/// `g in 0..=32767` and `d in 1..=65535`.
///
/// Returns `0` when `d == 0 || d > 65535` (signaling `udiv` fallback in VS).
#[inline]
pub fn pack_fast_udiv_magic(d: u32) -> u32 {
    if d == 0 || d > 65535 {
        return 0;
    }
    let sh = 31 - d.leading_zeros();
    let s = 16 + sh;
    let m = (1u64 << s).div_ceil(u64::from(d)) as u32;
    debug_assert!(m <= 0x1_0000 && s <= 31);
    (s << 20) | m
}

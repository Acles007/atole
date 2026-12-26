//! Pure Rust LLVM 3.7 DXIL parser and rewriter (`mesh-hybrid-rs`).
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]`) with zero LLVM or `dxcompiler.dll`
//! runtime dependencies. Handles DXBC containers (including the DirectX DXBC
//! MD5 hash), LLVM 3.7 bitstreams, binary-to-text IR decoding, `MsMeta`/`AsInfo`
//! extraction, `lower16`, `AS -> CS`, and `MS -> CS`/`VS` lowering (ABI 11).
//!
//! # Example: Safe Rust `MS`/`AS` shader option planning and DXBC container parsing
//!
//! ```
//! use mh_dxil::{
//!     null_vs_bytecode, parse_dxil_part, should_prefer_direct_r16, ConvertMsOptions,
//!     DxbcContainer, CONVERT_ABI_CURRENT,
//! };
//!
//! assert_eq!(CONVERT_ABI_CURRENT, 11);
//!
//! // Inspect a built-in DXBC container purely in safe Rust (no dxcompiler.dll).
//! let vs_dxbc = null_vs_bytecode();
//! let container = DxbcContainer::parse(&vs_dxbc).expect("valid DXBC container");
//! let dxil_bytes = container.find_part(b"DXIL").expect("DXIL chunk present");
//! let (hdr, bitcode) = parse_dxil_part(dxil_bytes).expect("valid DXIL part");
//! assert_eq!(hdr.shader_kind, 1); // Vertex Shader
//! assert!(!bitcode.is_empty());
//!
//! // Build conversion options for Mesh Shader -> Compute Shader lowering.
//! let opts_fast = ConvertMsOptions::fast_r16_direct(true);
//! let opts_fb = ConvertMsOptions::fallback(true, 64);
//! assert!(opts_fast.index_only);
//! assert!(opts_fb.has_as);
//! assert!(!should_prefer_direct_r16(""));
//! ```

#![forbid(unsafe_code)]

use std::fmt;

pub mod bitcode;
pub mod convert_as;
pub mod convert_ms;
pub mod dxbc;
pub mod ir;
pub mod meta;
pub mod ps_sanitize;
pub mod pull_vs;
pub mod static_topo;

/// Converter ABI version aligned with `mh_abi::registry::CONVERT_ABI_CURRENT`.
pub const CONVERT_ABI_CURRENT: u32 = mh_abi::registry::CONVERT_ABI_CURRENT;

/// Typed error returned by all fallible operations in `mh-dxil`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DxilError {
    /// Structural or bounds error in a DXBC container or chunk.
    InvalidDxbc(&'static str),
    /// Descriptive error in a DXBC container or chunk.
    InvalidDxbcMsg(String),
    /// Malformed or unsupported LLVM 3.7 bitstream encoding.
    InvalidBitcode(String),
    /// Malformed or incomplete LLVM 3.7 IR or DXIL metadata.
    InvalidIr(String),
    /// Feature or shader model not supported by the converter.
    Unsupported(String),
    /// Unsupported primitive output topology code.
    InvalidTopology(u32),
    /// Amplification/mesh payload byte size out of supported range.
    PayloadOutOfRange { actual: i64, max: u32 },
    /// `MetaFile` / `VariantMeta` contract validation failure.
    MetaValidation(String),
}

impl fmt::Display for DxilError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDxbc(msg) => write!(f, "invalid DXBC: {msg}"),
            Self::InvalidDxbcMsg(msg) => write!(f, "invalid DXBC: {msg}"),
            Self::InvalidBitcode(msg) => write!(f, "invalid LLVM 3.7 bitcode: {msg}"),
            Self::InvalidIr(msg) => write!(f, "invalid DXIL IR: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported DXIL feature: {msg}"),
            Self::InvalidTopology(t) => write!(f, "unsupported output topology: {t}"),
            Self::PayloadOutOfRange { actual, max } => {
                write!(f, "payload_bytes {actual} out of supported range (max {max})")
            }
            Self::MetaValidation(msg) => write!(f, "meta validation failed: {msg}"),
        }
    }
}

impl std::error::Error for DxilError {}

pub use convert_as::{convert_as, convert_as_from_dxbc, AsConvertResult};
pub use convert_ms::{
    convert_ms, convert_ms_from_dxbc, convert_ms_to_vs, convert_ms_to_vs_from_dxbc,
    counts_can_exceed_prims, gen_vs, vs_mode_blocker, ConvertMsOptions, MsConvertMeta,
    MsConvertResult, VsConvertResult,
};
pub use meta::K_EMU_VS_PARAMS_OFFSET;
pub use dxbc::{
    build_dxil_part, dxbc_md5, null_vs_bytecode, parse_dxil_part, parse_hash_part, parse_psv0,
    parse_rdef_header, parse_sfi0, parse_sig1, shader_needs_native16, DxbcContainer, DxbcPart,
    DxbcSigElement, DxilProgramHeader, Psv0Info, RdefHeader, SFI0_NATIVE_16BIT_OPS,
    SFI0_REQUIRES_BARYCENTRICS,
};
pub use meta::{
    cache_meta_matches_request, compute_bundle_crc, compute_bundle_crc_ex,
    extract_as_info_from_dxbc, extract_ms_meta_from_dxbc, parse_as_info, parse_ms_disassembly,
    parse_ms_info, set_tier0_vs_meta, should_prefer_direct_r16,
    should_prefer_direct_r16_from_dxbc, should_prefer_direct_r16_with_mode, tier0_vs_meta,
    validate_variant_basic, AsInfo, CacheMatchRequest, MetaFile, MsInfo, MsMeta, VariantMeta,
};
pub use ps_sanitize::{
    dxbc_requires_barycentrics, sanitize_ps_barycentrics_ll, PsBarycentricsSanitize,
    SHADER_FLAG_BARYCENTRICS,
};
pub use pull_vs::{
    analyze_pull_vs_eligibility, analyze_pull_vs_eligibility_from_dxbc, convert_ms_to_pull_vs,
    convert_ms_to_pull_vs_from_dxbc, PullVsConvertResult, PullVsEligibility,
};
pub use static_topo::{
    analyze_static_topology_eligibility, analyze_static_topology_eligibility_from_dxbc,
    StaticTopologyInfo,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_abi_matches_mh_abi() {
        assert_eq!(CONVERT_ABI_CURRENT, 11);
    }
}

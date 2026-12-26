//! Safe binary ABI contracts for `mesh-hybrid-rs`.
//!
//! Provides byte-for-byte parity with `mesh-hybrid` C++ v0.8.0:
//! - [`registry`]: `mesh_registry.bin` v1 (ABI 11, explicit LE, CRC32, O(1) open-addressing lookup)
//! - [`pso_cache`]: `pso_cache.bin` v2 (`AdapterLuid`, `driver_version`, stages `0..=5` incl. `AsCs` and `GfxTier0`)
//! - [`pipeline_lib`]: `pipeline_lib.bin` MHPL v1 (64-byte header, header + payload CRC32)
//! - [`crc32`]: IEEE 802.3 CRC-32 (`0xEDB88320`)
//! - [`hash`]: SplitMix64 `mix64`, FNV-1a 64, SHA-256 (FIPS 180-4), and canonical `layout_hash`
//!
//! # Example: Build, parse, and resolve `mesh_registry.bin` (ABI 11)
//!
//! ```
//! use mh_abi::{
//!     compute_layout_hash, LayoutKey, MregClassification, MregEntry, RegistryEntrySpec,
//!     RegistryTable, CONVERT_ABI_CURRENT,
//! };
//!
//! let layout_hash = compute_layout_hash(&LayoutKey {
//!     layout_version: 1,
//!     convert_abi: CONVERT_ABI_CURRENT,
//!     dxil_ms_hash: 0x1111_2222_3333_4444,
//!     dxil_ps_hash: 0,
//!     dxil_as_hash: 0,
//!     root_sig_hash: 0x5555_6666_7777_8888,
//!     numthreads_x: 128,
//!     numthreads_y: 1,
//!     numthreads_z: 1,
//!     shader_max_verts: 64,
//!     shader_max_prims: 126,
//!     output_topology: 3,
//!     policy: 0,
//! }).expect("valid layout key");
//!
//! let mut entry = MregEntry::default();
//! entry.identity.mesh_group_id = 42;
//! entry.identity.layout_hash = layout_hash;
//! entry.identity.dxil_ms_hash = 0x1111_2222_3333_4444;
//! entry.identity.root_sig_hash = 0x5555_6666_7777_8888;
//! entry.geometry.numthreads_x = 128;
//! entry.geometry.numthreads_y = 1;
//! entry.geometry.numthreads_z = 1;
//! entry.geometry.shader_max_verts = 64;
//! entry.geometry.shader_max_prims = 126;
//! entry.geometry.output_topology = 3;
//! entry.geometry.index_size = 4;
//! entry.geometry.unique_vertex_index_size = 4;
//! entry.classify.classification = MregClassification::StaticFastPath as u32;
//! entry.classify.convert_abi = CONVERT_ABI_CURRENT;
//!
//! let bytes = RegistryTable::build_bytes(&[RegistryEntrySpec::new(entry)])
//!     .expect("serialize registry");
//! let table = RegistryTable::from_bytes(&bytes).expect("parse registry");
//! let res = table.resolve(layout_hash);
//! assert!(res.found);
//! assert_eq!(res.entry.unwrap().identity.mesh_group_id, 42);
//! ```

#![forbid(unsafe_code)]

pub mod codegen;
pub mod crc32;
pub mod hash;
pub mod meta_index;
pub mod pipeline_lib;
pub mod pso_cache;
pub mod registry;

pub use codegen::{dxil_cache_dir, dxil_cache_dir_name, DXIL_CODEGEN_REV};
pub use crc32::{crc32_ieee, crc32_update};
pub use hash::{
    compute_layout_hash, compute_stream_fast_hash, fast_hash64, fnv1a64, fnv1a64_le16,
    layout_canonical_bytes, mix64, mix_identity_with_core, sha256, sha256_u64, LayoutKey,
    LAYOUT_POLICY_NEEDS_LOWER16,
};
pub use meta_index::{
    default_meta_index_path, entry_flags as meta_index_flags, MetaIndexBuilder, MetaIndexEntry,
    MetaIndexError, MetaIndexHeader, MetaIndexQuery, MetaIndexTable, NO_BLOB,
};
pub use pipeline_lib::{
    default_pipeline_lib_path, make_pipeline_key, PipelineLibFile, PipelineLibHeader,
};
pub use pso_cache::{
    compute_gfx_aux_hash, default_pso_cache_path, is_safe_pod_gfx_subobject, write_atomic,
    PsoCacheEntry, PsoCacheFile, PsoStage,
};
pub use registry::{
    MregClassification, MregEntry, MregFlags, MregHeader, RegistryEntrySpec, RegistryError,
    RegistryTable, Resolution, CONVERT_ABI_CURRENT,
};

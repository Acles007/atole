//! Pure-Rust DXBC container parser/writer, DirectX MD5 digest, chunk parsers,
//! and precompiled `NullVsBytecode()`.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/dxil/null_vs_blob.h` and the DXBC/SFI0/PSV0
//! parsing helpers in `refs/mesh-hybrid-cpp/src/proxy/ms_meta.cpp`.

use crate::DxilError;

pub const DXBC_MAGIC: [u8; 4] = *b"DXBC";
pub const DXIL_MAGIC: [u8; 4] = *b"DXIL";
pub const MAX_DXBC_PARTS: usize = 64;

/// `D3D_SHADER_REQUIRES_MINIMUM_PRECISION` bit in `SFI0`.
pub const SFI0_MINIMUM_PRECISION: u64 = 0x20;
/// `D3D_SHADER_REQUIRES_NATIVE_16BIT_OPS` bit in `SFI0`.
pub const SFI0_NATIVE_16BIT_OPS: u64 = 0x4_0000;
/// `D3D_SHADER_REQUIRES_BARYCENTRICS` bit in `SFI0`.
pub const SFI0_REQUIRES_BARYCENTRICS: u64 = 0x2_0000;

/// Shader kind values in the DXIL program header (`program_version >> 16`).
pub const SHADER_KIND_PIXEL: u16 = 0;
pub const SHADER_KIND_VERTEX: u16 = 1;
pub const SHADER_KIND_COMPUTE: u16 = 5;
pub const SHADER_KIND_MESH: u16 = 13;
pub const SHADER_KIND_AMPLIFICATION: u16 = 14;

/// Precompiled signed `vs_6_0` DXIL blob for `NullVsBytecode()`.
/// Source: `float4 main() : SV_Position { return asfloat(0x7fc00000); }`
/// Copied verbatim from `refs/mesh-hybrid-cpp/src/dxil/null_vs_blob.h`.
pub const NULL_VS_BYTECODE: [u8; 1404] = [
    0x44, 0x58, 0x42, 0x43, 0xf1, 0x98, 0xa4, 0x0e, 0x44, 0x3d, 0xb8, 0x2a, 0x48, 0xe9, 0x15, 0xc0,
    0x70, 0xc5, 0xa3, 0x3c, 0x01, 0x00, 0x00, 0x00, 0x7c, 0x05, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
    0x38, 0x00, 0x00, 0x00, 0x48, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x94, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x00, 0x00, 0x1c, 0x01, 0x00, 0x00, 0x53, 0x46, 0x49, 0x30, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x53, 0x47, 0x31, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x4f, 0x53, 0x47, 0x31, 0x34, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x53, 0x56, 0x5f, 0x50, 0x6f, 0x73, 0x69, 0x74,
    0x69, 0x6f, 0x6e, 0x00, 0x50, 0x53, 0x56, 0x30, 0x64, 0x00, 0x00, 0x00, 0x34, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x6d, 0x61, 0x69,
    0x6e, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x44, 0x03, 0x03, 0x04, 0x00, 0x00,
    0x48, 0x41, 0x53, 0x48, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0xf7, 0x0e, 0x79,
    0xfb, 0x94, 0x10, 0x73, 0x30, 0xb7, 0x7f, 0x15, 0xba, 0x21, 0x26, 0xda, 0x44, 0x58, 0x49, 0x4c,
    0x58, 0x04, 0x00, 0x00, 0x60, 0x00, 0x01, 0x00, 0x16, 0x01, 0x00, 0x00, 0x44, 0x58, 0x49, 0x4c,
    0x00, 0x01, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x40, 0x04, 0x00, 0x00, 0x42, 0x43, 0xc0, 0xde,
    0x21, 0x0c, 0x00, 0x00, 0x0d, 0x01, 0x00, 0x00, 0x0b, 0x82, 0x20, 0x00, 0x02, 0x00, 0x00, 0x00,
    0x13, 0x00, 0x00, 0x00, 0x07, 0x81, 0x23, 0x91, 0x41, 0xc8, 0x04, 0x49, 0x06, 0x10, 0x32, 0x39,
    0x92, 0x01, 0x84, 0x0c, 0x25, 0x05, 0x08, 0x19, 0x1e, 0x04, 0x8b, 0x62, 0x80, 0x10, 0x45, 0x02,
    0x42, 0x92, 0x0b, 0x42, 0x84, 0x10, 0x32, 0x14, 0x38, 0x08, 0x18, 0x4b, 0x0a, 0x32, 0x42, 0x88,
    0x48, 0x90, 0x14, 0x20, 0x43, 0x46, 0x88, 0xa5, 0x00, 0x19, 0x32, 0x42, 0xe4, 0x48, 0x0e, 0x90,
    0x11, 0x22, 0xc4, 0x50, 0x41, 0x51, 0x81, 0x8c, 0xe1, 0x83, 0xe5, 0x8a, 0x04, 0x21, 0x46, 0x06,
    0x51, 0x18, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x1b, 0x88, 0xe0, 0xff, 0xff, 0xff, 0xff, 0x07,
    0x40, 0x02, 0x00, 0x00, 0x49, 0x18, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x13, 0x82, 0x00, 0x00,
    0x89, 0x20, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x32, 0x22, 0x08, 0x09, 0x20, 0x64, 0x85, 0x04,
    0x13, 0x22, 0xa4, 0x84, 0x04, 0x13, 0x22, 0xe3, 0x84, 0xa1, 0x90, 0x14, 0x12, 0x4c, 0x88, 0x8c,
    0x0b, 0x84, 0x84, 0x4c, 0x10, 0x28, 0x23, 0x00, 0x25, 0x00, 0x8a, 0x39, 0x02, 0x30, 0x98, 0x23,
    0x40, 0x66, 0x00, 0x8a, 0x01, 0x33, 0x43, 0x45, 0x36, 0x10, 0x90, 0x02, 0x03, 0x00, 0x00, 0x00,
    0x13, 0x14, 0x72, 0xc0, 0x87, 0x74, 0x60, 0x87, 0x36, 0x68, 0x87, 0x79, 0x68, 0x03, 0x72, 0xc0,
    0x87, 0x0d, 0xaf, 0x50, 0x0e, 0x6d, 0xd0, 0x0e, 0x7a, 0x50, 0x0e, 0x6d, 0x00, 0x0f, 0x7a, 0x30,
    0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90, 0x0e, 0x71, 0xa0, 0x07, 0x73, 0x20, 0x07,
    0x6d, 0x90, 0x0e, 0x78, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90, 0x0e, 0x71, 0x60, 0x07, 0x7a,
    0x30, 0x07, 0x72, 0xd0, 0x06, 0xe9, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90,
    0x0e, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe6, 0x10, 0x07, 0x76, 0xa0, 0x07,
    0x73, 0x20, 0x07, 0x6d, 0x60, 0x0e, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe6,
    0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x6d, 0xe0, 0x0e, 0x78, 0xa0, 0x07, 0x71, 0x60,
    0x07, 0x7a, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x43, 0x9e, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x86, 0x3c, 0x06, 0x10, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x64, 0x81, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x32, 0x1e, 0x98, 0x10,
    0x19, 0x11, 0x4c, 0x90, 0x8c, 0x09, 0x26, 0x47, 0xc6, 0x04, 0x43, 0x9a, 0x12, 0x18, 0x01, 0x28,
    0x89, 0x62, 0x28, 0x83, 0xf2, 0x20, 0x2a, 0x89, 0x32, 0x28, 0x84, 0x11, 0x00, 0xca, 0xb1, 0x04,
    0x80, 0x00, 0x00, 0x00, 0x79, 0x18, 0x00, 0x00, 0x3c, 0x00, 0x00, 0x00, 0x1a, 0x03, 0x4c, 0x90,
    0x46, 0x02, 0x13, 0x44, 0x8f, 0x0c, 0x6f, 0xec, 0xed, 0x4d, 0x0c, 0x24, 0xc6, 0x25, 0xc7, 0x45,
    0xc6, 0x06, 0x46, 0xc6, 0x25, 0xe6, 0x06, 0x04, 0x45, 0x26, 0x86, 0x4c, 0x06, 0xc7, 0xec, 0x46,
    0xe6, 0x26, 0x65, 0x43, 0x10, 0x4c, 0x10, 0x06, 0x61, 0x82, 0x30, 0x0c, 0x1b, 0x84, 0x81, 0x98,
    0x20, 0x0c, 0xc4, 0x06, 0x61, 0x30, 0x28, 0xd8, 0xcd, 0x4d, 0x10, 0x86, 0x62, 0xc3, 0x80, 0x24,
    0xc4, 0x04, 0x21, 0x61, 0x36, 0x04, 0xcb, 0x04, 0x41, 0x00, 0x48, 0xb4, 0x85, 0xa5, 0xb9, 0x71,
    0x99, 0xb2, 0xfa, 0x82, 0x7a, 0x9b, 0x4b, 0xa3, 0x4b, 0x7b, 0x73, 0x9b, 0x20, 0x10, 0xc8, 0x04,
    0x81, 0x48, 0x36, 0x04, 0xc4, 0x04, 0x81, 0x50, 0x26, 0x08, 0xc4, 0x32, 0x41, 0x18, 0x8c, 0x09,
    0xc2, 0x70, 0x6c, 0x10, 0x2a, 0x6b, 0xc3, 0x42, 0x3c, 0x50, 0x24, 0x4d, 0xc3, 0x44, 0x50, 0xd7,
    0x86, 0x00, 0xdb, 0x30, 0x00, 0x19, 0xb0, 0xa1, 0x68, 0x1c, 0x0d, 0x00, 0xaa, 0xb0, 0xb1, 0xd9,
    0xb5, 0xb9, 0xa4, 0x91, 0x95, 0xb9, 0xd1, 0x4d, 0x09, 0x82, 0x2a, 0x64, 0x78, 0x2e, 0x76, 0x65,
    0x72, 0x73, 0x69, 0x6f, 0x6e, 0x53, 0x02, 0xa2, 0x09, 0x19, 0x9e, 0x8b, 0x5d, 0x18, 0x9b, 0x5d,
    0x99, 0xdc, 0x94, 0xc0, 0xa8, 0x43, 0x86, 0xe7, 0x32, 0x87, 0x16, 0x46, 0x56, 0x26, 0xd7, 0xf4,
    0x46, 0x56, 0xc6, 0x36, 0x25, 0x48, 0xea, 0x90, 0xe1, 0xb9, 0xd8, 0xa5, 0x95, 0xdd, 0x25, 0x91,
    0x4d, 0xd1, 0x85, 0xd1, 0x95, 0x4d, 0x09, 0x96, 0x3a, 0x64, 0x78, 0x2e, 0x65, 0x6e, 0x74, 0x72,
    0x79, 0x50, 0x6f, 0x69, 0x6e, 0x74, 0x73, 0x53, 0x02, 0x0d, 0x00, 0x00, 0x79, 0x18, 0x00, 0x00,
    0x4c, 0x00, 0x00, 0x00, 0x33, 0x08, 0x80, 0x1c, 0xc4, 0xe1, 0x1c, 0x66, 0x14, 0x01, 0x3d, 0x88,
    0x43, 0x38, 0x84, 0xc3, 0x8c, 0x42, 0x80, 0x07, 0x79, 0x78, 0x07, 0x73, 0x98, 0x71, 0x0c, 0xe6,
    0x00, 0x0f, 0xed, 0x10, 0x0e, 0xf4, 0x80, 0x0e, 0x33, 0x0c, 0x42, 0x1e, 0xc2, 0xc1, 0x1d, 0xce,
    0xa1, 0x1c, 0x66, 0x30, 0x05, 0x3d, 0x88, 0x43, 0x38, 0x84, 0x83, 0x1b, 0xcc, 0x03, 0x3d, 0xc8,
    0x43, 0x3d, 0x8c, 0x03, 0x3d, 0xcc, 0x78, 0x8c, 0x74, 0x70, 0x07, 0x7b, 0x08, 0x07, 0x79, 0x48,
    0x87, 0x70, 0x70, 0x07, 0x7a, 0x70, 0x03, 0x76, 0x78, 0x87, 0x70, 0x20, 0x87, 0x19, 0xcc, 0x11,
    0x0e, 0xec, 0x90, 0x0e, 0xe1, 0x30, 0x0f, 0x6e, 0x30, 0x0f, 0xe3, 0xf0, 0x0e, 0xf0, 0x50, 0x0e,
    0x33, 0x10, 0xc4, 0x1d, 0xde, 0x21, 0x1c, 0xd8, 0x21, 0x1d, 0xc2, 0x61, 0x1e, 0x66, 0x30, 0x89,
    0x3b, 0xbc, 0x83, 0x3b, 0xd0, 0x43, 0x39, 0xb4, 0x03, 0x3c, 0xbc, 0x83, 0x3c, 0x84, 0x03, 0x3b,
    0xcc, 0xf0, 0x14, 0x76, 0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x68, 0x87, 0x72, 0x68, 0x07, 0x37,
    0x80, 0x87, 0x70, 0x90, 0x87, 0x70, 0x60, 0x07, 0x76, 0x28, 0x07, 0x76, 0xf8, 0x05, 0x76, 0x78,
    0x87, 0x77, 0x80, 0x87, 0x5f, 0x08, 0x87, 0x71, 0x18, 0x87, 0x72, 0x98, 0x87, 0x79, 0x98, 0x81,
    0x2c, 0xee, 0xf0, 0x0e, 0xee, 0xe0, 0x0e, 0xf5, 0xc0, 0x0e, 0xec, 0x30, 0x03, 0x62, 0xc8, 0xa1,
    0x1c, 0xe4, 0xa1, 0x1c, 0xcc, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xdc, 0x61, 0x1c, 0xca, 0x21, 0x1c,
    0xc4, 0x81, 0x1d, 0xca, 0x61, 0x06, 0xd6, 0x90, 0x43, 0x39, 0xc8, 0x43, 0x39, 0x98, 0x43, 0x39,
    0xc8, 0x43, 0x39, 0xb8, 0xc3, 0x38, 0x94, 0x43, 0x38, 0x88, 0x03, 0x3b, 0x94, 0xc3, 0x2f, 0xbc,
    0x83, 0x3c, 0xfc, 0x82, 0x3b, 0xd4, 0x03, 0x3b, 0xb0, 0xc3, 0x0c, 0xc4, 0x21, 0x07, 0x7c, 0x70,
    0x03, 0x7a, 0x28, 0x87, 0x76, 0x80, 0x87, 0x19, 0xd1, 0x43, 0x0e, 0xf8, 0xe0, 0x06, 0xe4, 0x20,
    0x0e, 0xe7, 0xe0, 0x06, 0xf6, 0x10, 0x0e, 0xf2, 0xc0, 0x0e, 0xe1, 0x90, 0x0f, 0xef, 0x50, 0x0f,
    0xf4, 0x00, 0x00, 0x00, 0x71, 0x20, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x16, 0x50, 0x0d, 0x97,
    0xef, 0x3c, 0xbe, 0x34, 0x39, 0x11, 0x81, 0x52, 0xd3, 0x43, 0x4d, 0x7e, 0x71, 0xdb, 0x06, 0x40,
    0x30, 0x00, 0xd2, 0x00, 0x61, 0x20, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00, 0x13, 0x04, 0x41, 0x2c,
    0x10, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x34, 0xa5, 0x40, 0x54, 0x02, 0x45, 0x40, 0x35,
    0x46, 0x00, 0x82, 0x20, 0xc8, 0xff, 0x01, 0x00, 0x23, 0x06, 0x09, 0x00, 0x82, 0x60, 0x60, 0x40,
    0x84, 0xe3, 0x18, 0xc1, 0x88, 0x41, 0x02, 0x80, 0x20, 0x18, 0x18, 0x10, 0xe1, 0x38, 0x43, 0x30,
    0x62, 0x90, 0x00, 0x20, 0x08, 0x06, 0x06, 0x44, 0x38, 0x8e, 0x10, 0x8c, 0x18, 0x24, 0x00, 0x08,
    0x82, 0x81, 0x01, 0x11, 0x8e, 0x83, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00,
];

/// Returns a fresh copy of the signed `vs_6_0` null vertex shader container.
pub fn null_vs_bytecode() -> Vec<u8> {
    NULL_VS_BYTECODE.to_vec()
}

// ---------------------------------------------------------------------------
// DirectX DXBC modified MD5 digest
// ---------------------------------------------------------------------------

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, //
    5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, //
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, //
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee, 0xf57c_0faf, 0x4787_c62a, 0xa830_4613,
    0xfd46_9501, 0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be, 0x6b90_1122, 0xfd98_7193,
    0xa679_438e, 0x49b4_0821, 0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa, 0xd62f_105d,
    0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8, 0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
    0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a, 0xfffa_3942, 0x8771_f681, 0x6d9d_6122,
    0xfde5_380c, 0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70, 0x289b_7ec6, 0xeaa1_27fa,
    0xd4ef_3085, 0x0488_1d05, 0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665, 0xf429_2244,
    0x432a_ff97, 0xab94_23a7, 0xfc93_a039, 0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
    0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1, 0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb,
    0xeb86_d391,
];

fn md5_compress(state: &mut [u32; 4], block: &[u8; 64]) {
    let mut m = [0u32; 16];
    for (i, word) in m.iter_mut().enumerate() {
        let base = i * 4;
        *word = u32::from_le_bytes([block[base], block[base + 1], block[base + 2], block[base + 3]]);
    }
    let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
    for i in 0..64 {
        let (f, g) = if i < 16 {
            ((b & c) | (!b & d), i)
        } else if i < 32 {
            ((d & b) | (!d & c), (5 * i + 1) % 16)
        } else if i < 48 {
            (b ^ c ^ d, (3 * i + 5) % 16)
        } else {
            (c ^ (b | !d), (7 * i) % 16)
        };
        let sum = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(sum.rotate_left(MD5_S[i]));
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
}

/// Computes the DirectX DXBC container MD5 digest over `container[20..]`.
///
/// DirectX uses standard MD5 compression with its modified final-block length
/// padding (`bit_len` at start and `(n << 1) | 1` at end when `n % 64 < 56`).
pub fn dxbc_md5(container: &[u8]) -> Result<[u8; 16], DxilError> {
    if container.len() < 20 {
        return Err(DxilError::InvalidDxbc("container smaller than 20 bytes"));
    }
    let src = &container[20..];
    let n = src.len();
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

    let mut off = 0usize;
    while n - off >= 64 {
        let mut blk = [0u8; 64];
        blk.copy_from_slice(&src[off..off + 64]);
        md5_compress(&mut state, &blk);
        off += 64;
    }

    let rem = &src[off..];
    let r = rem.len();
    let bit_len = (n as u32).wrapping_mul(8);
    let tail_hi = (n as u32).wrapping_shl(1) | 1;

    if r >= 56 {
        let mut b1 = [0u8; 64];
        b1[..r].copy_from_slice(rem);
        b1[r] = 0x80;
        md5_compress(&mut state, &b1);

        let mut b2 = [0u8; 64];
        b2[0..4].copy_from_slice(&bit_len.to_le_bytes());
        b2[60..64].copy_from_slice(&tail_hi.to_le_bytes());
        md5_compress(&mut state, &b2);
    } else {
        let mut b1 = [0u8; 64];
        b1[0..4].copy_from_slice(&bit_len.to_le_bytes());
        b1[4..4 + r].copy_from_slice(rem);
        b1[4 + r] = 0x80;
        b1[60..64].copy_from_slice(&tail_hi.to_le_bytes());
        md5_compress(&mut state, &b1);
    }

    let mut out = [0u8; 16];
    for (i, w) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// LE slice helpers
// ---------------------------------------------------------------------------

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, DxilError> {
    let end = off
        .checked_add(2)
        .ok_or(DxilError::InvalidDxbc("offset overflow reading u16"))?;
    let s = buf
        .get(off..end)
        .ok_or(DxilError::InvalidDxbc("truncated u16"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, DxilError> {
    let end = off
        .checked_add(4)
        .ok_or(DxilError::InvalidDxbc("offset overflow reading u32"))?;
    let s = buf
        .get(off..end)
        .ok_or(DxilError::InvalidDxbc("truncated u32"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, DxilError> {
    let end = off
        .checked_add(8)
        .ok_or(DxilError::InvalidDxbc("offset overflow reading u64"))?;
    let s = buf
        .get(off..end)
        .ok_or(DxilError::InvalidDxbc("truncated u64"))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

// ---------------------------------------------------------------------------
// DXBC Container
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DxbcPart {
    pub fourcc: [u8; 4],
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DxbcContainer {
    pub hash: [u8; 16],
    pub version: u32,
    pub parts: Vec<DxbcPart>,
}

impl DxbcContainer {
    /// Parses a DXBC container with strict bounds and overflow checks.
    pub fn parse(bytes: &[u8]) -> Result<Self, DxilError> {
        if bytes.len() < 32 {
            return Err(DxilError::InvalidDxbc("container smaller than 32-byte header"));
        }
        if bytes[0..4] != DXBC_MAGIC {
            return Err(DxilError::InvalidDxbc("missing DXBC magic"));
        }
        let mut hash = [0u8; 16];
        hash.copy_from_slice(&bytes[4..20]);
        let version = read_u32_le(bytes, 20)?;
        let total_size = read_u32_le(bytes, 24)? as usize;
        if total_size < 32 || total_size > bytes.len() {
            return Err(DxilError::InvalidDxbc("total_size out of bounds"));
        }
        let part_count = read_u32_le(bytes, 28)? as usize;
        if part_count > MAX_DXBC_PARTS {
            return Err(DxilError::InvalidDxbc("part_count exceeds MAX_DXBC_PARTS (64)"));
        }
        let table_end = 32usize
            .checked_add(
                part_count
                    .checked_mul(4)
                    .ok_or(DxilError::InvalidDxbc("part offset table overflow"))?,
            )
            .ok_or(DxilError::InvalidDxbc("part offset table overflow"))?;
        if table_end > total_size {
            return Err(DxilError::InvalidDxbc("part offset table exceeds total_size"));
        }

        let mut parts = Vec::with_capacity(part_count);
        for i in 0..part_count {
            let off = read_u32_le(bytes, 32 + i * 4)? as usize;
            let hdr_end = off
                .checked_add(8)
                .ok_or(DxilError::InvalidDxbc("part header offset overflow"))?;
            if hdr_end > total_size {
                return Err(DxilError::InvalidDxbc("part header exceeds total_size"));
            }
            let fourcc = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
            let part_size = read_u32_le(bytes, off + 4)? as usize;
            let data_end = hdr_end
                .checked_add(part_size)
                .ok_or(DxilError::InvalidDxbc("part payload size overflow"))?;
            if data_end > total_size {
                return Err(DxilError::InvalidDxbc("part payload exceeds total_size"));
            }
            parts.push(DxbcPart {
                fourcc,
                data: bytes[hdr_end..data_end].to_vec(),
            });
        }

        Ok(Self {
            hash,
            version,
            parts,
        })
    }

    /// Serializes the container and signs bytes `[4..20]` with `dxbc_md5`.
    pub fn to_bytes(&self) -> Result<Vec<u8>, DxilError> {
        if self.parts.len() > MAX_DXBC_PARTS {
            return Err(DxilError::InvalidDxbc("too many DXBC parts"));
        }
        let header_size = 32usize
            .checked_add(
                self.parts
                    .len()
                    .checked_mul(4)
                    .ok_or(DxilError::InvalidDxbc("offset table overflow"))?,
            )
            .ok_or(DxilError::InvalidDxbc("header size overflow"))?;
        let mut total = header_size;
        let mut offsets = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            if part.data.len() > u32::MAX as usize {
                return Err(DxilError::InvalidDxbc("part exceeds u32 length"));
            }
            offsets.push(
                u32::try_from(total).map_err(|_| DxilError::InvalidDxbc("container exceeds 4 GiB"))?,
            );
            total = total
                .checked_add(8)
                .and_then(|v| v.checked_add(part.data.len()))
                .ok_or(DxilError::InvalidDxbc("container size overflow"))?;
        }
        let total_u32 =
            u32::try_from(total).map_err(|_| DxilError::InvalidDxbc("container exceeds 4 GiB"))?;

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&DXBC_MAGIC);
        out.extend_from_slice(&[0u8; 16]); // placeholder hash
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&total_u32.to_le_bytes());
        out.extend_from_slice(&(self.parts.len() as u32).to_le_bytes());
        for off in offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }
        for part in &self.parts {
            out.extend_from_slice(&part.fourcc);
            out.extend_from_slice(&(part.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&part.data);
        }

        let digest = dxbc_md5(&out)?;
        out[4..20].copy_from_slice(&digest);
        Ok(out)
    }

    /// Returns true if `raw`'s stored hash matches `dxbc_md5(raw)`.
    pub fn verify_hash(&self, raw: &[u8]) -> bool {
        dxbc_md5(raw).map(|d| d == self.hash).unwrap_or(false)
    }

    /// Finds the first part with the requested FourCC.
    pub fn find_part(&self, fourcc: &[u8; 4]) -> Option<&[u8]> {
        self.parts
            .iter()
            .find(|p| &p.fourcc == fourcc)
            .map(|p| p.data.as_slice())
    }

    /// Replaces the first part matching `fourcc` or appends a new part.
    pub fn replace_or_add_part(&mut self, fourcc: [u8; 4], data: Vec<u8>) {
        if let Some(existing) = self.parts.iter_mut().find(|p| p.fourcc == fourcc) {
            existing.data = data;
        } else {
            self.parts.push(DxbcPart { fourcc, data });
        }
    }

    /// Extracts the `DXIL` program header and raw LLVM 3.7 bitcode bytes.
    pub fn dxil_bitcode(&self) -> Result<(DxilProgramHeader, &[u8]), DxilError> {
        let part = self
            .find_part(&DXIL_MAGIC)
            .ok_or(DxilError::InvalidDxbc("missing DXIL part"))?;
        parse_dxil_part(part)
    }
}

// ---------------------------------------------------------------------------
// Chunk parsers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DxilProgramHeader {
    pub shader_kind: u16,
    pub major: u8,
    pub minor: u8,
    pub size_in_uint32: u32,
    pub dxil_major: u8,
    pub dxil_minor: u8,
    pub bitcode_offset: u32,
    pub bitcode_size: u32,
}

/// Parses a `DXIL` chunk payload (24-byte header + bitcode).
pub fn parse_dxil_part(part: &[u8]) -> Result<(DxilProgramHeader, &[u8]), DxilError> {
    if part.len() < 24 {
        return Err(DxilError::InvalidDxbc("DXIL part shorter than 24 bytes"));
    }
    let program_version = read_u32_le(part, 0)?;
    let size_in_uint32 = read_u32_le(part, 4)?;
    if part[8..12] != DXIL_MAGIC {
        return Err(DxilError::InvalidDxbc("DXIL part missing inner DXIL magic"));
    }
    let dxil_version = read_u32_le(part, 12)?;
    let bitcode_offset = read_u32_le(part, 16)?;
    let bitcode_size = read_u32_le(part, 20)?;

    // `bitcode_offset` is measured from byte 8 (start of the inner DXIL header).
    let start = 8usize
        .checked_add(bitcode_offset as usize)
        .ok_or(DxilError::InvalidDxbc("DXIL bitcode_offset overflow"))?;
    let end = start
        .checked_add(bitcode_size as usize)
        .ok_or(DxilError::InvalidDxbc("DXIL bitcode_size overflow"))?;
    if end > part.len() {
        return Err(DxilError::InvalidDxbc("DXIL bitcode slice out of bounds"));
    }

    let hdr = DxilProgramHeader {
        shader_kind: (program_version >> 16) as u16,
        major: ((program_version >> 4) & 0xF) as u8,
        minor: (program_version & 0xF) as u8,
        size_in_uint32,
        dxil_major: ((dxil_version >> 8) & 0xFF) as u8,
        dxil_minor: (dxil_version & 0xFF) as u8,
        bitcode_offset,
        bitcode_size,
    };
    Ok((hdr, &part[start..end]))
}

/// Builds a 4-byte-padded `DXIL` chunk payload wrapping `bitcode`.
pub fn build_dxil_part(
    shader_kind: u16,
    major: u8,
    minor: u8,
    dxil_major: u8,
    dxil_minor: u8,
    bitcode: &[u8],
) -> Vec<u8> {
    let pad = (4 - (bitcode.len() & 3)) & 3;
    let total_len = 24 + bitcode.len() + pad;
    let size_in_uint32 = (total_len / 4) as u32;
    let program_version = ((shader_kind as u32) << 16)
        | (((major & 0xF) as u32) << 4)
        | ((minor & 0xF) as u32);
    let dxil_version = ((dxil_major as u32) << 8) | (dxil_minor as u32);

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&program_version.to_le_bytes());
    out.extend_from_slice(&size_in_uint32.to_le_bytes());
    out.extend_from_slice(&DXIL_MAGIC);
    out.extend_from_slice(&dxil_version.to_le_bytes());
    out.extend_from_slice(&16u32.to_le_bytes()); // bitcode_offset relative to byte 8
    out.extend_from_slice(&(bitcode.len() as u32).to_le_bytes());
    out.extend_from_slice(bitcode);
    out.resize(total_len, 0);
    out
}

/// Parses the 64-bit shader feature flags from an `SFI0` chunk payload.
pub fn parse_sfi0(part: &[u8]) -> Result<u64, DxilError> {
    read_u64_le(part, 0)
}

#[inline]
pub const fn sfi0_has_low_precision(flags: u64) -> bool {
    (flags & (SFI0_NATIVE_16BIT_OPS | SFI0_MINIMUM_PRECISION)) != 0
}

/// Returns `true` if `dxbc` is a valid DXBC container with `SFI0` bit `0x40000` set.
/// Mirrors `mh::emu::ShaderNeedsNative16`.
pub fn shader_needs_native16(dxbc: &[u8]) -> bool {
    let Ok(container) = DxbcContainer::parse(dxbc) else {
        return false;
    };
    let Some(sfi0) = container.find_part(b"SFI0") else {
        return false;
    };
    parse_sfi0(sfi0)
        .map(|flags| (flags & SFI0_NATIVE_16BIT_OPS) != 0)
        .unwrap_or(false)
}

/// Parsed subset of `PSV0` (`PSVRuntimeInfo1` / `PSVRuntimeInfo2`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Psv0Info {
    pub info_size: u32,
    pub stage: u8,
    pub mesh_output_topology: u8,
    pub max_output_vertices: u16,
    pub max_output_primitives: u16,
    pub num_threads: [u32; 3],
    pub uses_view_id: bool,
    pub sig_input_elements: u8,
    pub sig_output_elements: u8,
    pub sig_patch_const_or_prim_elements: u8,
    pub payload_bytes_raw: u32,
}

/// Parses a `PSV0` chunk payload.
/// Offsets match `refs/mesh-hybrid-cpp/src/proxy/ms_meta.cpp::ExtractMsMetaFromDxbc`.
pub fn parse_psv0(part: &[u8]) -> Result<Psv0Info, DxilError> {
    if part.len() < 4 {
        return Err(DxilError::InvalidDxbc("PSV0 chunk shorter than 4 bytes"));
    }
    let info_size = read_u32_le(part, 0)?;
    let info_end = 4usize
        .checked_add(info_size as usize)
        .ok_or(DxilError::InvalidDxbc("PSV0 info_size overflow"))?;
    if info_end > part.len() {
        return Err(DxilError::InvalidDxbc("PSV0 info_size exceeds chunk length"));
    }
    if info_size < 36 {
        return Err(DxilError::InvalidDxbc("PSV0 runtime info shorter than v0 (36 B)"));
    }
    let d = &part[4..info_end];
    let stage = d[24];
    let uses_view_id = d[25] != 0;
    let mesh_output_topology = d[27];
    let sig_input_elements = d[28];
    let sig_output_elements = d[29];
    let sig_patch_const_or_prim_elements = d[30];
    let max_output_vertices = read_u16_le(d, 12)?;
    let max_output_primitives = read_u16_le(d, 14)?;
    let num_threads = if d.len() >= 48 {
        [read_u32_le(d, 36)?, read_u32_le(d, 40)?, read_u32_le(d, 44)?]
    } else {
        [0, 0, 0]
    };
    let payload_bytes_raw = if stage == 14 {
        read_u32_le(d, 0)?
    } else if stage == 13 {
        read_u32_le(d, 4)?
    } else {
        0
    };
    Ok(Psv0Info {
        info_size,
        stage,
        mesh_output_topology,
        max_output_vertices,
        max_output_primitives,
        num_threads,
        uses_view_id,
        sig_input_elements,
        sig_output_elements,
        sig_patch_const_or_prim_elements,
        payload_bytes_raw,
    })
}

/// Element in a `DXBC` signature chunk (`ISG1`/`OSG1`/`PSG1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DxbcSigElement {
    pub stream: u32,
    pub name: String,
    pub semantic_index: u32,
    pub system_value: u32,
    pub component_type: u32,
    pub register: u32,
    pub mask: u8,
    pub rw_mask: u8,
    pub min_precision: u32,
}

/// Parses an `ISG1`, `OSG1`, or `PSG1` signature chunk (32-byte element stride).
pub fn parse_sig1(part: &[u8]) -> Result<Vec<DxbcSigElement>, DxilError> {
    if part.len() < 8 {
        return Err(DxilError::InvalidDxbc("SIG1 chunk shorter than 8 bytes"));
    }
    let count = read_u32_le(part, 0)? as usize;
    let first_off = read_u32_le(part, 4)? as usize;
    if count > 256 {
        return Err(DxilError::InvalidDxbc("SIG1 element count exceeds 256"));
    }
    let table_end = first_off
        .checked_add(
            count
                .checked_mul(32)
                .ok_or(DxilError::InvalidDxbc("SIG1 table overflow"))?,
        )
        .ok_or(DxilError::InvalidDxbc("SIG1 table overflow"))?;
    if table_end > part.len() {
        return Err(DxilError::InvalidDxbc("SIG1 element table out of bounds"));
    }

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = first_off + i * 32;
        let stream = read_u32_le(part, base)?;
        let name_off = read_u32_le(part, base + 4)? as usize;
        let semantic_index = read_u32_le(part, base + 8)?;
        let system_value = read_u32_le(part, base + 12)?;
        let component_type = read_u32_le(part, base + 16)?;
        let register = read_u32_le(part, base + 20)?;
        let mask = part[base + 24];
        let rw_mask = part[base + 25];
        let min_precision = read_u32_le(part, base + 28)?;

        if name_off >= part.len() {
            return Err(DxilError::InvalidDxbc("SIG1 semantic name offset out of bounds"));
        }
        let nul = part[name_off..]
            .iter()
            .position(|&b| b == 0)
            .ok_or(DxilError::InvalidDxbc("SIG1 semantic name missing NUL terminator"))?;
        let name = String::from_utf8(part[name_off..name_off + nul].to_vec())
            .map_err(|_| DxilError::InvalidDxbc("SIG1 semantic name not valid UTF-8"))?;

        out.push(DxbcSigElement {
            stream,
            name,
            semantic_index,
            system_value,
            component_type,
            register,
            mask,
            rw_mask,
            min_precision,
        });
    }
    Ok(out)
}

/// Header of a `RDEF` chunk (resource definition).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdefHeader {
    pub cbuffer_count: u32,
    pub cbuffer_offset: u32,
    pub binding_count: u32,
    pub binding_offset: u32,
    pub target_version: u32,
    pub flags: u32,
    pub creator_offset: u32,
}

/// Parses the 28-byte header of an `RDEF` chunk.
pub fn parse_rdef_header(part: &[u8]) -> Result<RdefHeader, DxilError> {
    if part.len() < 28 {
        return Err(DxilError::InvalidDxbc("RDEF chunk shorter than 28 bytes"));
    }
    Ok(RdefHeader {
        cbuffer_count: read_u32_le(part, 0)?,
        cbuffer_offset: read_u32_le(part, 4)?,
        binding_count: read_u32_le(part, 8)?,
        binding_offset: read_u32_le(part, 12)?,
        target_version: read_u32_le(part, 16)?,
        flags: read_u32_le(part, 20)?,
        creator_offset: read_u32_le(part, 24)?,
    })
}

/// Parses a `HASH` chunk (`flags: u32`, `digest: [u8; 16]`).
pub fn parse_hash_part(part: &[u8]) -> Result<(u32, [u8; 16]), DxilError> {
    if part.len() < 20 {
        return Err(DxilError::InvalidDxbc("HASH chunk shorter than 20 bytes"));
    }
    let flags = read_u32_le(part, 0)?;
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&part[4..20]);
    Ok((flags, digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_vs_parses_and_roundtrips() {
        let raw = null_vs_bytecode();
        assert_eq!(raw.len(), 1404);
        let c = DxbcContainer::parse(&raw).expect("parse NullVs");
        assert!(c.verify_hash(&raw), "NullVs MD5 hash must verify");
        assert_eq!(c.version, 1);
        assert!(c.find_part(b"SFI0").is_some());
        assert!(c.find_part(b"ISG1").is_some());
        assert!(c.find_part(b"OSG1").is_some());
        assert!(c.find_part(b"PSV0").is_some());
        assert!(c.find_part(b"HASH").is_some());
        assert!(c.find_part(b"DXIL").is_some());

        let sfi = parse_sfi0(c.find_part(b"SFI0").unwrap()).unwrap();
        assert_eq!(sfi, 0);
        assert!(!shader_needs_native16(&raw));

        let osg = parse_sig1(c.find_part(b"OSG1").unwrap()).unwrap();
        assert_eq!(osg.len(), 1);
        assert_eq!(osg[0].name, "SV_Position");
        assert_eq!(osg[0].mask, 0x0F);

        let (hdr, bc) = c.dxil_bitcode().unwrap();
        assert_eq!(hdr.shader_kind, SHADER_KIND_VERTEX);
        assert_eq!(hdr.major, 6);
        assert_eq!(hdr.minor, 0);
        assert_eq!(hdr.dxil_major, 1);
        assert_eq!(hdr.dxil_minor, 0);
        assert_eq!(&bc[0..4], b"BC\xc0\xde");

        let psv = parse_psv0(c.find_part(b"PSV0").unwrap()).unwrap();
        assert_eq!(psv.stage, SHADER_KIND_VERTEX as u8);
        assert_eq!(psv.sig_output_elements, 1);

        let rebuilt = c.to_bytes().unwrap();
        assert_eq!(rebuilt, raw);
    }

    #[test]
    fn sfi0_native16_flags_detected() {
        let mut c = DxbcContainer::parse(&null_vs_bytecode()).unwrap();
        c.replace_or_add_part(*b"SFI0", 0u64.to_le_bytes().to_vec());
        let b0 = c.to_bytes().unwrap();
        assert!(!shader_needs_native16(&b0));

        c.replace_or_add_part(*b"SFI0", SFI0_NATIVE_16BIT_OPS.to_le_bytes().to_vec());
        let b1 = c.to_bytes().unwrap();
        assert!(shader_needs_native16(&b1));
        assert!(DxbcContainer::parse(&b1).unwrap().verify_hash(&b1));

        c.replace_or_add_part(*b"SFI0", (SFI0_NATIVE_16BIT_OPS | 1).to_le_bytes().to_vec());
        let b2 = c.to_bytes().unwrap();
        assert!(shader_needs_native16(&b2));
    }

    #[test]
    fn dxbc_md5_handles_long_tail_branch() {
        // Construct a container whose (len - 20) % 64 is in [56, 63] to exercise 2-block padding.
        let mut c = DxbcContainer::parse(&null_vs_bytecode()).unwrap();
        let mut pad = vec![0xABu8; 32];
        while (c.to_bytes().unwrap().len() - 20) % 64 < 56 {
            pad.push(0xCD);
            c.replace_or_add_part(*b"PRIV", pad.clone());
        }
        let raw = c.to_bytes().unwrap();
        assert!((raw.len() - 20) % 64 >= 56);
        let parsed = DxbcContainer::parse(&raw).unwrap();
        assert!(parsed.verify_hash(&raw));
    }

    #[test]
    fn dxil_part_build_roundtrips() {
        let bc = b"BC\xc0\xde\x01\x02\x03";
        let part = build_dxil_part(SHADER_KIND_MESH, 6, 5, 1, 5, bc);
        assert_eq!(part.len() % 4, 0);
        let (hdr, out_bc) = parse_dxil_part(&part).unwrap();
        assert_eq!(hdr.shader_kind, SHADER_KIND_MESH);
        assert_eq!(hdr.major, 6);
        assert_eq!(hdr.minor, 5);
        assert_eq!(hdr.dxil_major, 1);
        assert_eq!(hdr.dxil_minor, 5);
        assert_eq!(out_bc, bc);
    }

    #[test]
    fn rdef_and_hash_part_parse() {
        let mut rdef = [0u8; 28];
        rdef[0..4].copy_from_slice(&2u32.to_le_bytes());
        rdef[8..12].copy_from_slice(&3u32.to_le_bytes());
        let h = parse_rdef_header(&rdef).unwrap();
        assert_eq!(h.cbuffer_count, 2);
        assert_eq!(h.binding_count, 3);

        let c = DxbcContainer::parse(&null_vs_bytecode()).unwrap();
        let (flags, digest) = parse_hash_part(c.find_part(b"HASH").unwrap()).unwrap();
        assert_eq!(flags, 0);
        assert_eq!(digest[0], 0x30);
    }
}

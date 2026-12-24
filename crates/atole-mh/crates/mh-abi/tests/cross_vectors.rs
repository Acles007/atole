//! Exhaustive unit tests and byte-for-byte cross-language golden vectors
//! extracted from `refs/mesh-hybrid-cpp/tools/registry_schema.py`,
//! `tests/cpp/test_registry_loader.cpp`, and `tests/cpp/test_warmer_logic.cpp`.

use mh_abi::crc32::crc32_ieee;
use mh_abi::hash::mix64;
use mh_abi::pipeline_lib::{
    default_pipeline_lib_path, make_pipeline_key, PipelineLibFile, PipelineLibHeader,
    HEADER_SIZE as PL_HEADER_SIZE, MAGIC as PL_MAGIC, VERSION as PL_VERSION,
};
use mh_abi::pso_cache::{
    compute_gfx_aux_hash, default_pso_cache_path, is_safe_pod_gfx_subobject, PsoCacheEntry,
    PsoCacheFile, PsoCacheHeader, PsoStage, ENTRY_SIZE as PSO_ENTRY_SIZE,
    HEADER_SIZE as PSO_HEADER_SIZE, MAGIC as PSO_MAGIC, MAX_BLOB_BYTES as PSO_MAX_BLOB_BYTES,
    MAX_ENTRIES as PSO_MAX_ENTRIES, MAX_FILE_BYTES as PSO_MAX_FILE_BYTES, VERSION as PSO_VERSION,
};
use mh_abi::registry::{
    compute_file_crc, is_fallback_required, slot_for_layout_hash, EntryInvalidBits,
    MregClassification, MregClassify, MregEntry, MregFlags, MregGeometry, MregHeaderFlags,
    MregIdentity, MregLimits, MregNameArtifact, MregOutputTopology, RegistryEntrySpec,
    RegistryTable, ResolveReasonBits, CONVERT_ABI_CURRENT, HEADER_CRC_OFFSET, MREG_ENTRY_SIZE,
    MREG_HEADER_SIZE, MREG_MAGIC, MREG_NO_NAME, MREG_VERSION,
    VERTEX_ATTR_NORMAL, VERTEX_ATTR_POSITION,
};
use std::path::Path;

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn make_base_entry(layout_hash: u64, mgid: u64) -> MregEntry {
    MregEntry {
        identity: MregIdentity {
            mesh_group_id: mgid,
            layout_hash,
            dxil_ms_hash: 0x1000_0000_0000_0001,
            dxil_ps_hash: 0x2000_0000_0000_0002,
            dxil_as_hash: 0,
            root_sig_hash: 0x3000_0000_0000_0003,
            asset_hash: 0x4000_0000_0000_0004,
        },
        geometry: MregGeometry {
            vertex_stride: 24,
            vertex_count: 100,
            index_count: 300,
            meshlet_count: 2,
            unique_vertex_index_count: 100,
            primitive_index_count: 100,
            meshlet_subset_count: 1,
            index_subset_count: 1,
            last_meshlet_vert_count: 20,
            last_meshlet_prim_count: 30,
            vertex_attribute_mask: VERTEX_ATTR_POSITION | VERTEX_ATTR_NORMAL,
            index_size: 4,
            unique_vertex_index_size: 4,
            shader_max_verts: 64,
            shader_max_prims: 126,
            numthreads_x: 128,
            numthreads_y: 1,
            numthreads_z: 1,
            output_topology: MregOutputTopology::Triangle as u16,
        },
        classify: MregClassify {
            classification: MregClassification::StaticFastPath as u32,
            flags: MregFlags::INDEX_ONLY_FASTPATH,
            convert_abi: CONVERT_ABI_CURRENT,
            entry_crc32: 0,
        },
        limits: MregLimits {
            bbox_min: [-1.0, -2.0, -3.0],
            bbox_max: [1.0, 2.0, 3.0],
            sphere_center: [0.5, -0.25, 1.5],
            sphere_radius: 5.0,
        },
        name_artifact: MregNameArtifact {
            name_offset: MREG_NO_NAME,
            name_length: 0,
            artifact_crc32: 0xCAFE_BABE,
        },
    }
}

fn refresh_global_crc(v: &mut [u8]) {
    let crc = compute_file_crc(v);
    v[HEADER_CRC_OFFSET..HEADER_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
}

// ---------------------------------------------------------------------------
// Golden byte-for-byte cross-language vectors (from registry_schema.py)
// ---------------------------------------------------------------------------
const GOLDEN_EMPTY_HEX: &str = "4d524547010038000400000000000000b80000003800000038000000000000000000000000000000380000007fbe32b60000000000000000";

const GOLDEN_FAST_HEX: &str = "\
4d524547010038000700000001000000b800000038000000f000000008000000\
1001000012000000280100000062347a00000000000000008877665544332211\
4444333322221111010000000000001002000000000000200000000000000000\
0300000000000030040000000000004018000000640000002c01000002000000\
64000000640000000100000001000000140000001e0000000300000004000400\
40007e00800001000100030001000000000001000b000000e5f7bbd6000080bf\
000000c0000040c00000803f00000040000040400000003f000080be0000c03f\
0000a0400000000012000000bebafecaffffffff00000000ffffffffffffffff\
ffffffffffffffffffffffffffffffff447261676f6e5f4c4f44302fc3a9f09f\
9880000000000000";

const GOLDEN_COL_HEX: &str = "\
4d524547010038000700000003000000b8000000380000006002000008000000\
8002000026000000a80200004432fbd300000000000000000010000000000000\
42c61260990cbeaf111100000000000022220000000000000000000000000000\
3333000000000000444400000000000000000000030000000600000001000000\
0300000001000000010000000100000003000000010000000300000004000400\
40007e00800001000100030001000000000002000b000000eec7743c0000a0bf\
000020c0000000be0000e03f00002040000044400000003e000000000000003f\
000090400000000010000000785634120110000000000000edb15d97991388bd\
1211000000000000232200000000000000000000000000003433000000000000\
4544000000000000180000000400000007000000010000000400000001000000\
01000000010000000300000001000000030000000200020040007e0080000100\
0100030001000000000002000b0000001389f681000010c0000020c0000000be\
0000304000002040000044400000003e000080be0000003f3333934010000000\
0b000000000000000210000000000000ccd9ca51565f86801311000000000000\
2422000000000000000000000000000035330000000000004644000000000000\
1800000005000000080000000100000005000000010000000100000001000000\
0300000001000000030000000400040040007e00800001000100030002000000\
010000000b00000091a72d1e000050c0000020c0000000be0000704000002040\
000044400000003e000000bf0000003f666696401b0000000b00000000000000\
ffffffffffffffff000000000100000002000000ffffffffffffffffffffffff\
6d6573682dc3b1616e64c3ba2de29aa1e7a2b0e6929e2d6d6573687368617265\
642d6e616d650000";

#[test]
fn cross_vector_empty_registry_byte_exact() {
    let golden = decode_hex(GOLDEN_EMPTY_HEX);
    assert_eq!(golden.len(), 56);
    let built = RegistryTable::build_bytes(&[]).unwrap();
    assert_eq!(built, golden);

    let tbl = RegistryTable::from_bytes(&golden).unwrap();
    assert_eq!(tbl.entry_count(), 0);
    assert_eq!(tbl.invalid_entry_count(), 0);
    assert!(tbl.find_by_layout_hash(0x1234).is_none());
    let r = tbl.resolve(0x1234);
    assert!(!r.found && !r.use_fast_path && r.fallback_required);
    assert_eq!(
        r.effective_classification,
        MregClassification::FullComputeFallback
    );
}

#[test]
fn cross_vector_fast_path_utf8_byte_exact() {
    let golden = decode_hex(GOLDEN_FAST_HEX);
    assert_eq!(golden.len(), 296);

    let sp = RegistryEntrySpec::new(make_base_entry(
        0x1111_2222_3333_4444,
        0x1122_3344_5566_7788,
    ))
    .with_name("Dragon_LOD0/é😀".as_bytes());
    let built = RegistryTable::build_bytes(&[sp]).unwrap();
    assert_eq!(built, golden);

    let tbl = RegistryTable::from_bytes(&golden).unwrap();
    assert_eq!(tbl.entry_count(), 1);
    assert_eq!(tbl.header().crc32, 0x7a34_6200);
    let e = tbl.entry_at(0).unwrap();
    assert_eq!(e.classify.entry_crc32, 0xd6bb_f7e5);
    assert_eq!(tbl.name_of(e), Some("Dragon_LOD0/é😀"));
    assert!(tbl
        .find_by_layout_and_root_sig(0x1111_2222_3333_4444, 0x3000_0000_0000_0003)
        .is_some());
    assert!(tbl
        .find_by_layout_and_root_sig(0x1111_2222_3333_4444, 0x9999)
        .is_none());
    let r = tbl.resolve(0x1111_2222_3333_4444);
    assert!(r.found && r.use_fast_path && !r.fallback_required && !r.rejected);
    assert_eq!(r.reason, "fast_path");
    assert_eq!(r.reason_mask, 0);
}

#[test]
fn cross_vector_collisions_linear_probing_byte_exact() {
    let golden = decode_hex(GOLDEN_COL_HEX);
    assert_eq!(golden.len(), 680);

    let hashes = [
        0xafbe_0c99_6012_c642u64,
        0xbd88_1399_975d_b1edu64,
        0x8086_5f56_51ca_d9ccu64,
    ];
    let names = ["mesh-ñandú-⚡", "碰撞-mesh", "shared-name"];
    let mut specs = Vec::new();
    for (i, (&lh, nm)) in hashes.iter().zip(names.iter()).enumerate() {
        let e = MregEntry {
            identity: MregIdentity {
                mesh_group_id: 0x1000 + i as u64,
                layout_hash: lh,
                dxil_ms_hash: 0x1111 + i as u64,
                dxil_ps_hash: 0x2222 + i as u64,
                dxil_as_hash: 0,
                root_sig_hash: 0x3333 + i as u64,
                asset_hash: 0x4444 + i as u64,
            },
            geometry: MregGeometry {
                vertex_stride: if i == 0 { 0 } else { 24 },
                vertex_count: 3 + i as u32,
                index_count: 6 + i as u32,
                meshlet_count: 1,
                unique_vertex_index_count: 3 + i as u32,
                primitive_index_count: 1,
                meshlet_subset_count: 1,
                index_subset_count: 1,
                last_meshlet_vert_count: 3,
                last_meshlet_prim_count: 1,
                vertex_attribute_mask: 3,
                index_size: if i != 1 { 4 } else { 2 },
                unique_vertex_index_size: if i != 1 { 4 } else { 2 },
                shader_max_verts: 64,
                shader_max_prims: 126,
                numthreads_x: 128,
                numthreads_y: 1,
                numthreads_z: 1,
                output_topology: 3,
            },
            classify: MregClassify {
                classification: if i != 2 {
                    MregClassification::StaticFastPath as u32
                } else {
                    MregClassification::FullComputeFallback as u32
                },
                flags: if i != 2 {
                    MregFlags::ASSET_VERIFIED
                } else {
                    MregFlags::SKINNING
                },
                convert_abi: CONVERT_ABI_CURRENT,
                entry_crc32: 0,
            },
            limits: MregLimits {
                bbox_min: [-1.25 - i as f32, -2.5, -0.125],
                bbox_max: [1.75 + i as f32, 2.5, 3.0625],
                sphere_center: [0.125, if i == 0 { 0.0 } else { -0.25 * i as f32 }, 0.5],
                sphere_radius: 4.5 + i as f32 * 0.1,
            },
            name_artifact: MregNameArtifact {
                name_offset: MREG_NO_NAME,
                name_length: 0,
                artifact_crc32: if i == 0 { 0x1234_5678 } else { 0 },
            },
        };
        specs.push(RegistryEntrySpec::new(e).with_name(nm.as_bytes()));
    }

    let built = RegistryTable::build_bytes(&specs).unwrap();
    assert_eq!(built, golden);

    let tbl = RegistryTable::from_bytes(&golden).unwrap();
    assert_eq!(tbl.header().crc32, 0xd3fb_3244);
    for (i, (&lh, &nm)) in hashes.iter().zip(names.iter()).enumerate() {
        assert_eq!(slot_for_layout_hash(lh, 8), 2);
        let e = tbl.find_by_layout_hash(lh).unwrap();
        assert_eq!(tbl.name_of(e), Some(nm));
        let r = tbl.resolve(lh);
        if i == 0 {
            assert!(r.use_fast_path);
        } else if i == 1 {
            // artifact_crc32 == 0 degrades STATIC_FAST_PATH -> FULL_COMPUTE_FALLBACK
            assert!(!r.use_fast_path);
            assert_ne!(r.reason_mask & ResolveReasonBits::ARTIFACT_MISSING, 0);
        } else {
            assert!(!r.use_fast_path);
            assert_eq!(
                r.effective_classification,
                MregClassification::FullComputeFallback
            );
        }
    }
}

#[test]
fn registry_helpers_and_validation() {
    assert_eq!(MREG_MAGIC, 0x4745_524D);
    assert_eq!(MREG_VERSION, 1);
    assert_eq!(MREG_HEADER_SIZE, 56);
    assert_eq!(MREG_ENTRY_SIZE, 184);
    assert_eq!(mix64(0), 0xE220_A839_7B1D_CDAF);
    assert_eq!(mix64(1), 0x910A_2DEC_8902_5CC1);
    assert_eq!(slot_for_layout_hash(0x0123_4567_89AB_CDEF, 16), 13);

    assert!(!is_fallback_required(0));
    assert!(!is_fallback_required(MregFlags::NEEDS_LOWER16));
    assert!(!is_fallback_required(MregFlags::NAN_SANITIZED));
    assert!(!is_fallback_required(MregFlags::INDEX_ONLY_FASTPATH));
    assert!(!is_fallback_required(MregFlags::ASSET_VERIFIED));
    assert!(is_fallback_required(MregFlags::PSO_CREATE_FAILED));
    assert!(is_fallback_required(MregFlags::SV_PRIMITIVE_ID_IN_PS));
    assert!(is_fallback_required(1 << 18));
    for bit in 0..=11 {
        assert!(is_fallback_required(1 << bit));
    }

    // Corrupt empty header cases
    let empty = decode_hex(GOLDEN_EMPTY_HEX);
    let mut bad_flags = empty.clone();
    bad_flags[8] |= MregHeaderFlags::INDEX_PRESENT as u8;
    refresh_global_crc(&mut bad_flags);
    assert!(RegistryTable::from_bytes(&bad_flags).is_err());

    let mut bad_cap = empty.clone();
    bad_cap[28..32].copy_from_slice(&8u32.to_le_bytes());
    refresh_global_crc(&mut bad_cap);
    assert!(RegistryTable::from_bytes(&bad_cap).is_err());

    let mut bad_crc = empty;
    bad_crc[44] ^= 0xFF;
    assert!(RegistryTable::from_bytes(&bad_crc).is_err());
}

#[test]
fn registry_entry_invalid_crc_and_domains() {
    // Bad entry CRC is preserved for raw inspection, ignored by lookup/resolve.
    let e1 = make_base_entry(0x1111_2222_3333_4444, 1);
    let mut e2 = make_base_entry(0x2222_3333_4444_5555, 2);
    e2.classify.entry_crc32 = 0xDEAD_BEEF;
    let mut sp2 = RegistryEntrySpec::new(e2);
    sp2.auto_crc = false;
    let bytes = RegistryTable::build_bytes(&[RegistryEntrySpec::new(e1), sp2]).unwrap();
    let tbl = RegistryTable::from_bytes(&bytes).unwrap();
    assert_eq!(tbl.entry_count(), 2);
    assert_eq!(tbl.bad_crc_entry_count(), 1);
    assert_eq!(tbl.invalid_entry_count(), 1);
    assert_eq!(tbl.entry_at(1).unwrap().classify.entry_crc32, 0xDEAD_BEEF);
    assert_eq!(tbl.entry_invalid_mask(1), EntryInvalidBits::CRC);
    assert!(tbl.find_by_layout_hash(0x2222_3333_4444_5555).is_none());
    let r = tbl.resolve(0x2222_3333_4444_5555);
    assert!(!r.found && r.reason == "entry_invalid_crc");

    // ABI mismatch & AS present degrade STATIC_FAST_PATH -> FULL_COMPUTE_FALLBACK.
    let mut e_abi = make_base_entry(0x3333_4444_5555_6666, 3);
    e_abi.classify.convert_abi = CONVERT_ABI_CURRENT - 1;
    let mut e_as = make_base_entry(0x4444_5555_6666_7777, 4);
    e_as.identity.dxil_as_hash = 0xDEAD;
    let mut e_rej = make_base_entry(0x5555_6666_7777_8888, 5);
    e_rej.classify.classification = MregClassification::Rejected as u32;
    let bytes2 = RegistryTable::build_bytes(&[
        RegistryEntrySpec::new(e_abi),
        RegistryEntrySpec::new(e_as),
        RegistryEntrySpec::new(e_rej),
    ])
    .unwrap();
    let tbl2 = RegistryTable::from_bytes(&bytes2).unwrap();
    assert_eq!(
        tbl2.resolve(0x3333_4444_5555_6666).reason,
        "convert_abi_mismatch"
    );
    assert_eq!(tbl2.resolve(0x4444_5555_6666_7777).reason, "as_present");
    let r_rej = tbl2.resolve(0x5555_6666_7777_8888);
    assert!(r_rej.rejected && !r_rej.use_fast_path && r_rej.reason == "rejected");

    // Domain validation checks
    let mut bad_dom = make_base_entry(0x6666_7777_8888_9999, 6);
    bad_dom.geometry.output_topology = 4;
    bad_dom.geometry.index_size = 3;
    bad_dom.limits.bbox_min[0] = f32::NAN;
    bad_dom.limits.sphere_radius = -1.0;
    let b3 = RegistryTable::build_bytes(&[RegistryEntrySpec::new(bad_dom)]).unwrap();
    let t3 = RegistryTable::from_bytes(&b3).unwrap();
    let mask = t3.entry_invalid_mask(0);
    assert_ne!(mask & EntryInvalidBits::OUTPUT_TOPOLOGY, 0);
    assert_ne!(mask & EntryInvalidBits::INDEX_SIZE, 0);
    assert_ne!(mask & EntryInvalidBits::BBOX, 0);
    assert_ne!(mask & EntryInvalidBits::SPHERE_RADIUS, 0);
    assert!(t3.find_by_layout_hash(0x6666_7777_8888_9999).is_none());

    // Non-UTF8 name marks entry invalid (EntryInvalidBits::NAME)
    let mut sp_bad_utf8 = RegistryEntrySpec::new(make_base_entry(0x7777_8888_9999_AAAA, 7));
    sp_bad_utf8.name = Some(vec![0xFF, 0xFE]);
    let b4 = RegistryTable::build_bytes(&[sp_bad_utf8]).unwrap();
    let t4 = RegistryTable::from_bytes(&b4).unwrap();
    assert_eq!(t4.entry_invalid_mask(0), EntryInvalidBits::NAME);
    assert!(t4.name_of(t4.entry_at(0).unwrap()).is_none());
}

#[test]
fn pso_cache_v2_roundtrip_and_golden_aux_hash() {
    assert_eq!(PSO_MAGIC, 0x4350_484D);
    assert_eq!(PSO_VERSION, 2);
    assert_eq!(PSO_HEADER_SIZE, 64);
    assert_eq!(PSO_ENTRY_SIZE, 48);
    assert_eq!(PSO_MAX_ENTRIES, 4096);
    assert_eq!(PSO_MAX_BLOB_BYTES, 16 << 20);
    assert_eq!(PSO_MAX_FILE_BYTES, 256 << 20);

    // Golden ComputeGfxAuxHash vectors from Python mirror of pso_cache.h
    assert_eq!(
        compute_gfx_aux_hash(&[1, 2, 3, 4, 5, 6, 7, 8], &[0xAA, 0xBB]),
        0x00b1_9b83_87ae_cd1f
    );
    assert_eq!(compute_gfx_aux_hash(&[], &[]), 0x4193_fd1b_681d_cd25);

    // Safe POD gfx subobject whitelist
    for t in [8u32, 9, 10, 11, 13, 15, 16, 17, 18, 20, 21, 26, 27, 28] {
        assert!(is_safe_pod_gfx_subobject(t));
    }
    for t in [0u32, 1, 2, 7, 12, 14, 19, 22, 24, 25] {
        assert!(!is_safe_pod_gfx_subobject(t));
    }

    assert_eq!(default_pso_cache_path(""), "pso_cache.bin");
    assert_eq!(
        default_pso_cache_path(r"C:\repo\cache\translated"),
        r"C:\repo\cache\pso_cache.bin"
    );
    assert_eq!(
        default_pso_cache_path(r"C:\repo\cache\TRANSLATED\"),
        r"C:\repo\cache\pso_cache.bin"
    );
    assert_eq!(
        default_pso_cache_path(r"C:\repo\cache\other"),
        r"C:\repo\cache\other\pso_cache.bin"
    );

    // Roundtrip with all 5 stages (including AsCs = 4) + dedupe (last wins)
    let aux = compute_gfx_aux_hash(&[1, 2, 3, 4, 5, 6, 7, 8], &[0xAA, 0xBB]);
    let input = vec![
        PsoCacheEntry {
            layout_hash: 0x1111,
            bundle_crc32: 0xAAAA,
            stage: PsoStage::CsFast,
            aux_hash: 0,
            blob: vec![1, 2, 3, 4, 5, 6, 7, 8, 9], // replaced by next
        },
        PsoCacheEntry {
            layout_hash: 0x1111,
            bundle_crc32: 0xAAAA,
            stage: PsoStage::CsFast,
            aux_hash: 0,
            blob: vec![42, 43],
        },
        PsoCacheEntry {
            layout_hash: 0x1111,
            bundle_crc32: 0xAAAA,
            stage: PsoStage::CsFallback,
            aux_hash: 0,
            blob: vec![12, 13],
        },
        PsoCacheEntry {
            layout_hash: 0x2222,
            bundle_crc32: 0xBBBB,
            stage: PsoStage::GfxFast,
            aux_hash: aux,
            blob: vec![1, 2, 3],
        },
        PsoCacheEntry {
            layout_hash: 0x2222,
            bundle_crc32: 0xBBBB,
            stage: PsoStage::GfxFallback,
            aux_hash: aux,
            blob: vec![7; 8],
        },
        PsoCacheEntry {
            layout_hash: 0x3333,
            bundle_crc32: 0xCCCC,
            stage: PsoStage::AsCs,
            aux_hash: 0,
            blob: vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01],
        },
    ];
    let raw = PsoCacheFile::to_bytes(0x1122_3344_5566_7788, 0x0001_0002_0003_0004, input).unwrap();
    assert_eq!(raw.len() % 8, 0);

    let parsed = PsoCacheFile::from_bytes(&raw).unwrap();
    assert_eq!(parsed.adapter_luid, 0x1122_3344_5566_7788);
    assert_eq!(parsed.driver_version, 0x0001_0002_0003_0004);
    assert_eq!(parsed.entries.len(), 5);
    assert_eq!(
        parsed
            .find_entry(0x1111, 0xAAAA, PsoStage::CsFast, 0)
            .unwrap()
            .blob,
        vec![42, 43]
    );
    assert_eq!(
        parsed
            .find_entry(0x3333, 0xCCCC, PsoStage::AsCs, 0)
            .unwrap()
            .blob,
        vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01]
    );

    // Reject v1 cleanly
    let mut v1 = raw.clone();
    let mut h = PsoCacheHeader::from_le_bytes(v1[..64].try_into().unwrap());
    h.version = 1;
    h.crc32 = 0;
    v1[..64].copy_from_slice(&h.to_le_bytes());
    h.crc32 = crc32_ieee(&v1);
    v1[..64].copy_from_slice(&h.to_le_bytes());
    assert_eq!(
        PsoCacheFile::from_bytes(&v1).unwrap_err().0,
        "unsupported version"
    );

    // Reject corrupt blob / global CRC
    let mut corrupt = raw;
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0x01;
    assert!(PsoCacheFile::from_bytes(&corrupt).is_err());
}

#[test]
fn pipeline_lib_mhpl_v1_roundtrip_and_validation() {
    assert_eq!(PL_MAGIC, 0x4C50_484D);
    assert_eq!(PL_VERSION, 1);
    assert_eq!(PL_HEADER_SIZE, 64);

    assert_eq!(
        make_pipeline_key(0x0123_4567_89ab_cdef, 2, 0xdead_beef, 0xfeed_face_cafe_beef),
        "mh_0123456789abcdef_2_deadbeef_feedfacecafebeef"
    );
    assert_eq!(
        default_pipeline_lib_path(Path::new(r"C:\repo\cache\translated")),
        Path::new(r"C:\repo\cache\pipeline_lib.bin")
    );

    let payload = [0x10u8, 0x20, 0x30, 0x40, 0x55, 0xAA, 0xDE, 0xAD];
    let raw = PipelineLibFile::to_bytes(0x1111, 0x2222, 11, 4, &payload).unwrap();
    assert_eq!(raw.len(), 64 + payload.len());

    let hdr = PipelineLibHeader::from_le_bytes(raw[..64].try_into().unwrap());
    assert_eq!(hdr.magic, PL_MAGIC);
    assert_eq!(hdr.version, PL_VERSION);
    assert_eq!(hdr.header_size, 64);
    assert_eq!(hdr.convert_abi, 11);
    assert_eq!(hdr.entry_count, 4);
    assert_eq!(hdr.blob_size, payload.len() as u64);
    assert_eq!(hdr.blob_crc32, crc32_ieee(&payload));
    assert_eq!(hdr.header_crc32, hdr.compute_header_crc());

    let loaded = PipelineLibFile::from_bytes(&raw, 0x1111, 0x2222, 11).unwrap();
    assert_eq!(loaded.entry_count, 4);
    assert_eq!(loaded.blob, payload);

    assert_eq!(
        PipelineLibFile::from_bytes(&raw, 0x9999, 0x2222, 11)
            .unwrap_err()
            .0,
        "adapter_luid mismatch"
    );
    assert_eq!(
        PipelineLibFile::from_bytes(&raw, 0x1111, 0x9999, 11)
            .unwrap_err()
            .0,
        "driver_version mismatch"
    );
    assert_eq!(
        PipelineLibFile::from_bytes(&raw, 0x1111, 0x2222, 10)
            .unwrap_err()
            .0,
        "convert_abi mismatch"
    );

    let mut bad_blob = raw.clone();
    *bad_blob.last_mut().unwrap() ^= 0xFF;
    assert_eq!(
        PipelineLibFile::from_bytes(&bad_blob, 0x1111, 0x2222, 11)
            .unwrap_err()
            .0,
        "blob crc mismatch"
    );

    let mut bad_hdr = raw;
    bad_hdr[12] ^= 1;
    assert_eq!(
        PipelineLibFile::from_bytes(&bad_hdr, 0x1111, 0x2222, 11)
            .unwrap_err()
            .0,
        "header crc mismatch"
    );
}

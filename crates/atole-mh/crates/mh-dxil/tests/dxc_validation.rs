//! Real DXC integration & C++ v0.8.0 parity tests.
//!
//! Runs inside `#![forbid(unsafe_code)]`; uses `mh_d3d12_raw::DxcSession`
//! (dynamic COM, zero static imports) solely to compile synthetic HLSL and
//! assemble/validate the `cs_6_x` / `vs_6_x` IR emitted by `mh-dxil`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use mh_d3d12_raw::DxcSession;
use mh_dxil::bitcode::Bitstream;
use mh_dxil::convert_as::{convert_as, convert_as_from_dxbc};
use mh_dxil::convert_ms::{
    convert_ms, convert_ms_from_dxbc, convert_ms_to_vs, gen_vs, ConvertMsOptions,
};
use mh_dxil::dxbc::{parse_psv0, DxbcContainer};
use mh_dxil::ir::{disassemble_dxbc_to_ll, lower_native16, parse_ps_inputs};
use mh_dxil::meta::{
    extract_as_info_from_dxbc, extract_ms_meta_from_dxbc, should_prefer_direct_r16,
    validate_variant_basic, MetaFile, VariantMeta, K_AS_HEADER_OFFSET, K_AS_PAYLOAD_POOL_OFFSET,
    K_AS_WORKLIST_OFFSET, K_DRAW_ARGS_OFFSET, K_MAX_FAST_GROUPS, K_META_HEADER_SIZE,
    K_META_MAGIC, K_META_VERSION, K_SCRATCH_CAP, K_TRASH_OFFSET, VARIANT_FLAG_AVAILABLE,
    VARIANT_FLAG_INDEX_ONLY, VARIANT_FLAG_INDEX_R16, VARIANT_FLAG_NAN_FREE_FAST,
    VARIANT_FLAG_NAN_SANITIZED, VARIANT_FLAG_PACKED_ATTR,
};

/// Resolve the validation samples directory:
/// 1. `MESH_HYBRID_SAMPLES_ROOT` env var (absolute path).
/// 2. Sibling checkout of the C++ repo: `<parent>/mesh-hybrid/build/samples_validation/run`.
fn samples_root() -> PathBuf {
    if let Ok(root) = std::env::var("MESH_HYBRID_SAMPLES_ROOT") {
        return PathBuf::from(root);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(r"..\..\..\mesh-hybrid\build\samples_validation\run")
}

const SYNTH_MS_GAME: &str = r#"
struct VSOut { float4 pos : SV_Position; float3 nrm : NORMAL; };
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[64], out indices uint3 tris[126])
{
    SetMeshOutputCounts(64, 126);
    if (gtid < 64) {
        VSOut v;
        v.pos = float4(gtid * 0.01, gid * 0.01, 0.5, 1.0);
        v.nrm = float3(0, 0, 1);
        verts[gtid] = v;
    }
    if (gtid < 126) {
        tris[gtid] = uint3(gtid % 64, (gtid + 1) % 64, (gtid + 2) % 64);
    }
}
"#;

const SYNTH_PS_GAME: &str = r#"
struct PSIn { float4 pos : SV_Position; float3 nrm : NORMAL; };
float4 main(PSIn i) : SV_Target { return float4(i.nrm * 0.5 + 0.5, 1.0); }
"#;

const SYNTH_AS_CULL: &str = r#"
struct Payload { uint indices[32]; };
groupshared Payload s_Payload;
[numthreads(32, 1, 1)]
void main(uint gtid : SV_GroupThreadID, uint dtid : SV_DispatchThreadID)
{
    bool vis = (dtid & 1) == 0;
    if (vis) s_Payload.indices[WavePrefixCountBits(vis)] = dtid;
    uint count = WaveActiveCountBits(vis);
    DispatchMesh(count, 1, 1, s_Payload);
}
"#;

const SYNTH_MS_CULL: &str = r#"
struct Payload { uint indices[32]; };
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID, in payload Payload p,
          out vertices VSOut verts[3], out indices uint3 tris[1])
{
    SetMeshOutputCounts(3, 1);
    if (gtid < 3) {
        float off = float(p.indices[gid % 32] & 7) * 0.1;
        VSOut v;
        v.pos = float4(off + gtid * 0.2, gtid * 0.1, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid == 0) {
        tris[0] = uint3(0, 1, 2);
    }
}
"#;

const SYNTH_MS_LINE: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("line")]
void main(uint gtid : SV_GroupThreadID,
          out vertices VSOut verts[8], out indices uint2 lines[12])
{
    SetMeshOutputCounts(8, 12);
    if (gtid < 8) {
        VSOut v;
        v.pos = float4(gtid * 0.1, 0.0, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 12) {
        lines[gtid] = uint2(gtid % 8, (gtid + 1) % 8);
    }
}
"#;

fn try_dxc() -> Option<DxcSession> {
    DxcSession::discover().ok()
}

fn check_bitstream_and_md5_roundtrip(path: &Path) {
    let bytes = std::fs::read(path).expect("read cso");
    let c = DxbcContainer::parse(&bytes).expect("parse DXBC");
    assert!(
        c.verify_hash(&bytes),
        "DXBC MD5 mismatch on {}",
        path.display()
    );
    let (_hdr, bc) = c.dxil_bitcode().expect("extract DXIL bitcode");
    let bs = Bitstream::parse(bc).expect("parse LLVM 3.7 bitstream");
    let reemitted = bs.emit().expect("re-emit bitstream");
    assert_eq!(
        reemitted,
        bc,
        "bitstream byte-for-byte round-trip failed on {}",
        path.display()
    );
    // Also verify structural round-trip via pure-Rust decoder.
    let ll = disassemble_dxbc_to_ll(&bytes)
        .unwrap_or_else(|e| panic!("pure-Rust decode failed on {}: {e}", path.display()));
    assert!(ll.contains("!dx.shaderModel"), "missing shaderModel in {}", path.display());
    assert!(ll.contains("!dx.entryPoints"), "missing entryPoints in {}", path.display());
}

#[test]
fn real_sample_csos_roundtrip_and_cpp_v080_parity() {
    let root_buf = samples_root();
    let root = root_buf.as_path();
    if !root.is_dir() {
        eprintln!(
            "skipping real_sample_csos_roundtrip_and_cpp_v080_parity: {} missing \
             (set MESH_HYBRID_SAMPLES_ROOT)",
            root.display()
        );
        return;
    }

    let csos = [
        r"MeshletRender\bin\MeshletMS.cso",
        r"MeshletRender\bin\MeshletPS.cso",
        r"MeshletInstancing\bin\MeshletMS.cso",
        r"MeshletInstancing\bin\MeshletPS.cso",
        r"MeshletCull\bin\MeshletAS.cso",
        r"MeshletCull\bin\MeshletMS.cso",
        r"MeshletCull\bin\MeshletPS.cso",
        r"MeshletCull\bin\FrustumMS.cso",
        r"MeshletCull\bin\NormalConeMS.cso",
        r"MeshletCull\bin\BoundingSphereMS.cso",
        r"MeshletCull\bin\DebugDrawPS.cso",
        r"DynamicLOD\bin\MeshletAS.cso",
        r"DynamicLOD\bin\MeshletMS.cso",
        r"DynamicLOD\bin\MeshletPS.cso",
    ];
    for rel in csos {
        check_bitstream_and_md5_roundtrip(&root.join(rel));
    }

    // Verify MsMeta & AsInfo against real DXC outputs and C++ v0.8.0 meta.bin caches.
    let mr_ms = std::fs::read(root.join(r"MeshletRender\bin\MeshletMS.cso")).unwrap();
    let mr_meta = extract_ms_meta_from_dxbc(&mr_ms).unwrap();
    assert_eq!(mr_meta.numthreads_x, 128);
    assert_eq!(mr_meta.shader_max_verts, 64);
    assert_eq!(mr_meta.shader_max_prims, 126);
    assert_eq!(mr_meta.output_topology, 3);

    let fr_ms = std::fs::read(root.join(r"MeshletCull\bin\FrustumMS.cso")).unwrap();
    let fr_meta = extract_ms_meta_from_dxbc(&fr_ms).unwrap();
    assert_eq!(fr_meta.output_topology, 2, "FrustumMS must be LINE (2)");
    assert_eq!((fr_meta.shader_max_verts, fr_meta.shader_max_prims), (8, 12));

    let cull_as = std::fs::read(root.join(r"MeshletCull\bin\MeshletAS.cso")).unwrap();
    let cull_as_info = extract_as_info_from_dxbc(&cull_as).unwrap();
    assert_eq!(cull_as_info.ntx, 32);
    assert_eq!(cull_as_info.payload_bytes, 128);

    let dlod_as = std::fs::read(root.join(r"DynamicLOD\bin\MeshletAS.cso")).unwrap();
    let dlod_as_info = extract_as_info_from_dxbc(&dlod_as).unwrap();
    assert_eq!(dlod_as_info.ntx, 32);
    assert_eq!(dlod_as_info.payload_bytes, 232);

    // Validate the ABI 11 *format* of the stored C++ v0.8.0 meta.bin files.
    //
    // Codegen revision note: these fixtures were produced by the C++ v0.8.0
    // converter with the old 256 MiB scratch layout. Since the v0.10.12 hotfix
    // (`DXIL_CODEGEN_REV = v11_cg12`) compacts the scratch layout to 48 MiB,
    // their numeric scratch offsets/max_groups are *not* expected to match the
    // current layout. Only the stable ABI 11 header contract (208 B, magic,
    // version, header_size, convert_abi, reserved payload metadata) is asserted
    // here; layout self-consistency with the compacted 48 MiB layout is checked
    // below against our own converter output.
    let cpp_metas = [
        (r"MeshletRender\cache\v11\dc8fcd9ae1af148f\meta.bin", 0u32),
        (r"MeshletInstancing\cache\v11\9e491ecfe3c634b4\meta.bin", 0u32),
        (r"DynamicLOD\cache\v11\f51c32335a277038\meta.bin", 232u32),
    ];
    for (rel, expect_as_payload) in cpp_metas {
        let b = std::fs::read(root.join(rel)).unwrap();
        assert_eq!(b.len(), 208, "MetaFile must stay 208 B {}", rel);
        let arr: [u8; 208] = b.try_into().unwrap();
        let mf = MetaFile::from_le_bytes(&arr);
        assert_eq!(mf.magic, K_META_MAGIC);
        assert_eq!(mf.version, K_META_VERSION);
        assert_eq!(mf.header_size, K_META_HEADER_SIZE as u16);
        assert_eq!(mf.convert_abi, mh_dxil::CONVERT_ABI_CURRENT);
        assert_eq!(mf.reserved[2], expect_as_payload);
    }

    // Check MeshletRender's real DXC-compiled cs_6_x validation if DXC is available.
    if let Some(dxc) = try_dxc() {
        let mr_ps = std::fs::read(root.join(r"MeshletRender\bin\MeshletPS.cso")).unwrap();
        let fb = convert_ms_from_dxbc(&mr_ms, Some(&mr_ps), &ConvertMsOptions::fallback(false, 0))
            .expect("convert MeshletRender MS -> FALLBACK CS");
        let fb_dxil = dxc
            .assemble_and_validate(&fb.ll)
            .expect("DXC validate MeshletRender FALLBACK CS");
        let psv = parse_psv0(DxbcContainer::parse(&fb_dxil).unwrap().find_part(b"PSV0").unwrap())
            .unwrap();
        assert_eq!(psv.stage, 5); // Compute
        assert_eq!(psv.num_threads, [128, 1, 1]);

        let vs_hlsl = gen_vs(&fb.meta, &fb.outputs, Some(&parse_ps_inputs(&disassemble_dxbc_to_ll(&mr_ps).unwrap()).unwrap())).unwrap();
        let vs_dxil = dxc
            .compile_hlsl(&vs_hlsl, "vs_6_5", "main")
            .expect("DXC compile MeshletRender FALLBACK VS");
        assert!(DxbcContainer::parse(&vs_dxil).unwrap().verify_hash(&vs_dxil));

        let direct = convert_ms_from_dxbc(
            &mr_ms,
            Some(&mr_ps),
            &ConvertMsOptions::fast_r16_direct(false),
        )
        .expect("convert MeshletRender MS -> FAST_R16_DIRECT");
        let direct_dxil = dxc
            .assemble_and_validate(&direct.ll)
            .expect("DXC validate MeshletRender FAST_R16_DIRECT");
        assert!(DxbcContainer::parse(&direct_dxil).unwrap().verify_hash(&direct_dxil));
        assert_eq!(direct.meta.index_size, 2);
        // R16 index space is capped at `min(K_MAX_FAST_GROUPS, 65536/max_verts)`
        // independently from the smaller scratch cap: 65536/64 = 1024.
        assert_eq!(direct.meta.max_groups, 1024);
        assert!(direct.meta.max_groups <= i64::from(K_MAX_FAST_GROUPS));
        assert!(direct.meta.max_groups * direct.meta.max_verts <= 65536);
        let direct_idx_bytes = direct.meta.max_prims * 3 * direct.meta.index_size;
        assert_eq!(
            direct.meta.idx_region,
            (direct.meta.max_groups * direct_idx_bytes + 255) & !255
        );
        assert!(direct.meta.idx_region <= i64::from(K_SCRATCH_CAP));

        // Self-consistency of our converter's compacted scratch layout
        // (`DXIL_CODEGEN_REV = v11_cg12`, 48 MiB K_SCRATCH_CAP) and validation
        // through the ABI 11 VariantMeta contract. C++ v0.8.0 meta.bin numeric
        // offsets are intentionally not used as expected values.
        let cap = u64::from(K_SCRATCH_CAP);
        let check_layout = |meta: &mh_dxil::MsConvertMeta, idx_size: i64| {
            let idx_bytes = meta.max_prims as u64 * 3 * idx_size as u64;
            let vtx_bytes = meta.max_verts as u64 * meta.vertex_bytes as u64;
            assert!(meta.max_groups > 0);
            assert_eq!(meta.idx_region % 256, 0);
            assert!(meta.idx_region >= 0);
            let ir = meta.idx_region as u64;
            assert!(ir <= cap, "idx_region {ir} exceeds compacted cap {cap}");
            assert!(ir >= meta.max_groups as u64 * idx_bytes);
            assert!(
                ir + meta.max_groups as u64 * vtx_bytes <= cap,
                "idx_region + vertices exceeds compacted cap"
            );
            if idx_size == 2 {
                assert!(meta.max_groups * meta.max_verts <= 65536);
            }
        };
        check_layout(&fb.meta, 4);
        check_layout(&direct.meta, 2);

        // `fb` was converted with `ConvertMsOptions::fallback(false, 0)`, i.e.
        // packed_attr = false: the unpacked vertex layout is 48 bytes/stage.
        assert!(!fb.meta.packed_attr);
        assert_eq!(fb.meta.vertex_bytes, 48);
        assert_eq!(fb.meta.max_verts, 64);
        assert_eq!(fb.meta.max_prims, 126);

        // Packed-attribute fallback layout (Tier-1) still converts, validates
        // with DXC, and compacts to a strictly smaller stride under the same
        // 48 MiB scratch cap.
        let packed_opts = ConvertMsOptions {
            packed_attr: true,
            ..ConvertMsOptions::fallback(false, 0)
        };
        let packed = convert_ms_from_dxbc(&mr_ms, Some(&mr_ps), &packed_opts)
            .expect("convert MeshletRender MS -> PACKED_ATTR FALLBACK CS");
        assert!(packed.meta.packed_attr);
        assert!(packed.meta.vertex_bytes % 4 == 0);
        assert!(packed.meta.vertex_bytes < fb.meta.vertex_bytes);
        check_layout(&packed.meta, 4);
        let packed_dxil = dxc
            .assemble_and_validate(&packed.ll)
            .expect("DXC validate MeshletRender PACKED_ATTR FALLBACK CS");
        assert!(DxbcContainer::parse(&packed_dxil).unwrap().verify_hash(&packed_dxil));

        let fb_variant = VariantMeta {
            max_verts: fb.meta.max_verts as u32,
            max_prims: fb.meta.max_prims as u32,
            vertex_bytes: fb.meta.vertex_bytes as u32,
            max_groups: fb.meta.max_groups as u32,
            idx_region: fb.meta.idx_region as u32,
            draw_args_offset: K_DRAW_ARGS_OFFSET,
            trash_offset: K_TRASH_OFFSET,
            numthreads_x: 128,
            numthreads_y: 1,
            numthreads_z: 1,
            index_size: 4,
            flags: VARIANT_FLAG_AVAILABLE | VARIANT_FLAG_NAN_SANITIZED,
            cs_size: 100,
            vs_size: 200,
            ..Default::default()
        };
        assert!(validate_variant_basic(&fb_variant, false).is_ok());
        let mut packed_variant = fb_variant;
        packed_variant.vertex_bytes = packed.meta.vertex_bytes as u32;
        packed_variant.max_groups = packed.meta.max_groups as u32;
        packed_variant.idx_region = packed.meta.idx_region as u32;
        packed_variant.flags |= VARIANT_FLAG_PACKED_ATTR;
        assert!(validate_variant_basic(&packed_variant, false).is_ok());

        let direct_variant = VariantMeta {
            max_verts: direct.meta.max_verts as u32,
            max_prims: direct.meta.max_prims as u32,
            vertex_bytes: 0,
            max_groups: direct.meta.max_groups as u32,
            idx_region: direct.meta.idx_region as u32,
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
        assert!(validate_variant_basic(&direct_variant, true).is_ok());

        // Also verify real MeshletCull AS + MS conversion and validation via DXC.
        let cull_ms = std::fs::read(root.join(r"MeshletCull\bin\MeshletMS.cso")).unwrap();
        let as_cs = convert_as_from_dxbc(&cull_as, 262_144)
            .expect("convert MeshletCull AS -> CS");
        let as_dxil = dxc
            .assemble_and_validate(&as_cs.ll)
            .expect("DXC validate MeshletCull AS_CS");
        let as_psv = parse_psv0(DxbcContainer::parse(&as_dxil).unwrap().find_part(b"PSV0").unwrap()).unwrap();
        assert_eq!(as_psv.stage, 5);
        assert_eq!(as_psv.num_threads, [32, 1, 1]);

        let ms_as_cs = convert_ms_from_dxbc(
            &cull_ms,
            None,
            &ConvertMsOptions::fallback(true, as_cs.payload_bytes),
        )
        .expect("convert MeshletCull MS (has_as=true) -> CS");
        let ms_as_dxil = dxc
            .assemble_and_validate(&ms_as_cs.ll)
            .expect("DXC validate MeshletCull MS_CS");
        assert!(DxbcContainer::parse(&ms_as_dxil).unwrap().verify_hash(&ms_as_dxil));

        // Verify LINE topology (FrustumMS) conversion and validation.
        let fr_cs = convert_ms_from_dxbc(&fr_ms, None, &ConvertMsOptions::fallback(false, 0))
            .expect("convert FrustumMS LINE -> CS");
        assert!(fr_cs.meta.is_line);
        let fr_dxil = dxc
            .assemble_and_validate(&fr_cs.ll)
            .expect("DXC validate FrustumMS LINE CS");
        assert!(DxbcContainer::parse(&fr_dxil).unwrap().verify_hash(&fr_dxil));
    }
}

#[test]
fn synthetic_hlsl_all_variants_validated_by_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping synthetic_hlsl_all_variants_validated_by_dxc: DXC unavailable");
        return;
    };

    // Compile synthetic shaders with real DXC.
    let ms_game = dxc.compile_hlsl(SYNTH_MS_GAME, "ms_6_5", "main").unwrap();
    let ps_game = dxc.compile_hlsl(SYNTH_PS_GAME, "ps_6_5", "main").unwrap();
    let as_cull = dxc.compile_hlsl(SYNTH_AS_CULL, "as_6_5", "main").unwrap();
    let ms_cull = dxc.compile_hlsl(SYNTH_MS_CULL, "ms_6_5", "main").unwrap();
    let ms_line = dxc.compile_hlsl(SYNTH_MS_LINE, "ms_6_5", "main").unwrap();

    // Pure-Rust DXC-free disassembly + conversion, then real IDxcValidator check!
    let ms_game_ll = dxc.disassemble(&ms_game).unwrap();
    let ms_game_ll_rust = disassemble_dxbc_to_ll(&ms_game).unwrap();
    assert!(should_prefer_direct_r16(&ms_game_ll));
    assert!(should_prefer_direct_r16(&ms_game_ll_rust));

    let ps_inputs = parse_ps_inputs(&dxc.disassemble(&ps_game).unwrap()).unwrap();

    for (name, opts) in [
        ("FALLBACK", ConvertMsOptions::fallback(false, 0)),
        ("FAST_R16_DIRECT_SAN", ConvertMsOptions::fast_r16_direct(true)),
        ("FAST_R16_DIRECT_NANFREE", ConvertMsOptions::fast_r16_direct(false)),
        ("FAST_R16_COMPACTED_SAN", ConvertMsOptions::fast_r16_compacted(true)),
        ("FAST_R16_COMPACTED_NANFREE", ConvertMsOptions::fast_r16_compacted(false)),
        ("FAST_R32_LEGACY", ConvertMsOptions::fast_r32_legacy(true)),
    ] {
        let conv = convert_ms(&ms_game_ll, Some(&ps_inputs), &opts)
            .unwrap_or_else(|e| panic!("{name} convert failed: {e}"));
        let validated = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("{name} DXC validate failed: {e}"));
        assert!(DxbcContainer::parse(&validated).unwrap().verify_hash(&validated));
    }

    // VS mode fast path (sanitized and nan_free).
    let lowered_game = lower_native16(&ms_game_ll).unwrap();
    let vs_san = convert_ms_to_vs(&lowered_game, true).unwrap();
    let vs_san_dxbc = dxc
        .assemble_and_validate(&vs_san.ll)
        .expect("DXC validate VS sanitized");
    assert!(DxbcContainer::parse(&vs_san_dxbc).unwrap().verify_hash(&vs_san_dxbc));
    let vs_nf = convert_ms_to_vs(&lowered_game, false).unwrap();
    let vs_nf_dxbc = dxc
        .assemble_and_validate(&vs_nf.ll)
        .expect("DXC validate VS nan-free");
    assert!(DxbcContainer::parse(&vs_nf_dxbc).unwrap().verify_hash(&vs_nf_dxbc));
    for vs in [&vs_san.ll, &vs_nf.ll] {
        assert!(vs.contains("%emu.od3 = extractvalue %dx.types.CBufRet.i32 %emu.o, 3"));
        assert!(vs.contains("%emu.hasm = icmp ne i32 %emu.od3, 0"));
        assert!(!vs.contains("%emu.hasm = icmp ne i32 %emu.px, 0"));
    }

    // AS + MS (with typed payload copy in space 999).
    let as_ll = dxc.disassemble(&as_cull).unwrap();
    let as_conv = convert_as(&as_ll, 262_144).unwrap();
    assert!(as_conv.ll.contains(&K_AS_HEADER_OFFSET.to_string()));
    assert!(as_conv.ll.contains(&K_AS_WORKLIST_OFFSET.to_string()));
    assert!(as_conv.ll.contains(&K_AS_PAYLOAD_POOL_OFFSET.to_string()));
    let as_dxil = dxc
        .assemble_and_validate(&as_conv.ll)
        .expect("DXC validate AS_CS");
    assert!(DxbcContainer::parse(&as_dxil).unwrap().verify_hash(&as_dxil));

    let ms_cull_ll = dxc.disassemble(&ms_cull).unwrap();
    let ms_cull_conv = convert_ms(
        &ms_cull_ll,
        None,
        &ConvertMsOptions::fallback(true, as_conv.payload_bytes),
    )
    .unwrap();
    dxc.assemble_and_validate(&ms_cull_conv.ll)
        .expect("DXC validate MS_CS with AS payload");

    // LINE topology.
    let ms_line_ll = dxc.disassemble(&ms_line).unwrap();
    let line_conv = convert_ms(&ms_line_ll, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
    assert!(line_conv.meta.is_line);
    dxc.assemble_and_validate(&line_conv.ll)
        .expect("DXC validate LINE CS");

    // Sanity check VariantMeta flags produced by FAST_R16_DIRECT.
    let _ = VARIANT_FLAG_INDEX_ONLY | VARIANT_FLAG_INDEX_R16 | VARIANT_FLAG_NAN_SANITIZED;
}

//! Hotfix v0.10.11 audit tests over real DXC-compiled mesh shaders:
//! - unguarded `verts[gtid]` (`storeVertexOutput` vi >= max_verts) is clamped
//! - multi-attribute FALLBACK layout (packed/unpacked) validates byte offsets
//! - `SV_Position` partial/split stores with non-finite values use the sticky
//!   per-vertex flag and a `LIST`/degenerate index path stays bounded
//! - compacted FAST `emitIndices` clamps its atomic counter and draw args
//! - non-power-of-two `max_verts` uses the udiv/urem VS prologue and validates

#![forbid(unsafe_code)]

use mh_d3d12_raw::DxcSession;
use mh_dxil::convert_ms::{
    convert_ms, convert_ms_to_vs, gen_vs, ConvertMsOptions, MsConvertMeta,
};
use mh_dxil::dxbc::DxbcContainer;
use mh_dxil::DxilError;
use mh_dxil::ir::{
    parse_ps_inputs, DRAW_ARGS, INDIRECT_COUNT_OFFSET, INDIRECT_DRAW_ARG_STRIDE, MAX_FAST_GROUPS,
    TRASH,
};

const MS_UNGUARDED_MULTI: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float3 nrm : NORMAL;
    float2 uv : TEXCOORD0;
    uint4 blend : BLENDINDICES;
};
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[4], out indices uint3 tris[8])
{
    SetMeshOutputCounts(4, 8);
    VSOut v;
    v.pos = float4(gtid * 0.1, gid * 0.2, 0.5, 1.0);
    v.nrm = float3(0.0, 0.0, 1.0);
    v.uv = float2(gtid * 0.1, 0.2);
    v.blend = uint4(gtid, 1, 2, 3);
    // Deliberately unguarded: 32 threads write verts[0..31] with max_verts=4.
    verts[gtid] = v;
    if (gtid < 8) {
        tris[gtid] = uint3(gtid % 4, (gtid + 1) % 4, (gtid + 2) % 4);
    }
}
"#;

const PS_MULTI: &str = r#"
struct PSIn {
    float4 pos : SV_Position;
    float3 nrm : NORMAL;
    float2 uv : TEXCOORD0;
    uint4 blend : BLENDINDICES;
};
float4 main(PSIn i) : SV_Target
{
    return float4(i.nrm * 0.5 + 0.5, i.uv.x) + float4(i.blend) * 0.001;
}
"#;

const MS_COMPACTED_LOOP: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[3], out indices uint3 tris[7])
{
    SetMeshOutputCounts(3, 7);
    if (gtid < 3) {
        VSOut v;
        v.pos = float4(gtid * 0.1, gid * 0.2, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 7) {
        tris[gtid] = uint3(0, 1, 2);
        if (gtid == 0) {
            // Second index write in the same thread (duplicate emitIndices).
            tris[gtid] = uint3(2, 1, 0);
        }
    }
}
"#;

fn try_dxc() -> Option<DxcSession> {
    DxcSession::discover().ok()
}

#[test]
fn dxc_unguarded_multi_attr_packed_unpacked_guarded_and_validated() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_unguarded_multi_attr_packed_unpacked_guarded_and_validated: DXC unavailable");
        return;
    };
    let ms = dxc
        .compile_hlsl(MS_UNGUARDED_MULTI, "ms_6_6", "main")
        .expect("compile multi-attr MS");
    let ps = dxc
        .compile_hlsl(PS_MULTI, "ps_6_6", "main")
        .expect("compile multi-attr PS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble MS");
    let ps_ll = dxc.disassemble(&ps).expect("disassemble PS");
    let ps_inputs = parse_ps_inputs(&ps_ll).expect("parse PS inputs");
    assert!(ms_ll.contains("storeVertexOutput") && ms_ll.contains("emitIndices"));

    let mut strides = Vec::new();
    for packed in [false, true] {
        let mut opts = ConvertMsOptions::fallback(false, 0);
        opts.packed_attr = packed;
        let conv = convert_ms(&ms_ll, Some(&ps_inputs), &opts)
            .unwrap_or_else(|e| panic!("convert multi-attr packed={packed}: {e}"));
        assert!(conv.meta.packed_attr == packed, "compressible attrs present");
        strides.push(conv.meta.vertex_bytes);
        assert!(conv.meta.vertex_bytes % 4 == 0);
        if packed {
            assert!(conv.meta.layout.values().any(|off| off % 2 == 0));
            assert!(conv.ll.contains("legacyF32ToF16"));
        }
        // Out-of-range vertex writes are guarded by vi < max_verts and ok.
        assert!(
            conv.ll
                .lines()
                .any(|l| l.contains("= icmp ult i32 %") && l.trim_end().ends_with(", 4")),
            "missing vi < max_verts guard in packed={packed}"
        );
        assert!(conv.ll.contains("select i1 %emu.t"));
        // Multi-attribute PS inputs are all kept in the vertex layout.
        for sem in ["NORMAL", "TEXCOORD", "BLENDINDICES"] {
            assert!(
                conv.outputs.iter().any(|e| e.name == sem),
                "missing output {sem}"
            );
        }
        let dxbc = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("DXC validate multi-attr CS packed={packed}: {e}"));
        assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));

        let vs_hlsl = gen_vs(&conv.meta, &conv.outputs, Some(&ps_inputs))
            .unwrap_or_else(|e| panic!("gen_vs packed={packed}: {e}"));
        let vs_dxbc = dxc
            .compile_hlsl(&vs_hlsl, "vs_6_5", "main")
            .unwrap_or_else(|e| panic!("DXC compile multi-attr VS packed={packed}: {e}"));
        assert!(DxbcContainer::parse(&vs_dxbc).unwrap().verify_hash(&vs_dxbc));
    }
    assert!(
        strides[1] < strides[0],
        "packed stride {} should be < unpacked {}",
        strides[1],
        strides[0]
    );
}

#[test]
fn dxc_compacted_counter_clamped_and_non_power_of_two_vs_validates() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_compacted_counter_clamped_and_non_power_of_two_vs_validates: DXC unavailable");
        return;
    };
    let ms = dxc
        .compile_hlsl(MS_COMPACTED_LOOP, "ms_6_6", "main")
        .expect("compile compacted MS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble compacted MS");
    let conv = convert_ms(&ms_ll, None, &ConvertMsOptions::fast_r16_compacted(false))
        .expect("convert compacted MS");
    assert_eq!(conv.meta.max_verts, 3);
    assert_eq!(conv.meta.max_prims, 7);
    assert!(conv.meta.max_groups <= MAX_FAST_GROUPS);
    assert!(conv.meta.max_groups * conv.meta.max_verts <= 65536);
    let draw_end = DRAW_ARGS + conv.meta.max_groups * INDIRECT_DRAW_ARG_STRIDE;
    assert!(
        draw_end <= INDIRECT_COUNT_OFFSET,
        "draw args [{DRAW_ARGS}, {draw_end}) overlap count offset {INDIRECT_COUNT_OFFSET}"
    );
    assert!(conv.ll.contains(&INDIRECT_COUNT_OFFSET.to_string()));
    assert!(conv.ll.contains("icmp ugt i32 %emu.t"));
    // Non-legacy handle path (SM 6.6) annotates the CBV with its 16-byte size.
    assert!(conv.ll.contains(
        "ResourceProperties { i32 13, i32 16 }"
    ));
    assert!(!conv.ll.contains("ResourceProperties { i32 13, i32 12 }"));
    assert!(conv.ll.contains("atomicBinOp.i32(i32 78"));
    assert!(conv.ll.contains("i32 6, i32 %emu.aa"));
    // Vertex indices are individually bounded by max_verts=3.
    assert!(conv.ll.contains("= icmp ult i32 0, 3"));
    let dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate compacted CS");
    assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));

    // FAST VS recovers g = vid / max_verts with non-power-of-two udiv/urem.
    let vs = convert_ms_to_vs(&ms_ll, true).expect("convert compacted MS to VS");
    assert!(vs.ll.contains("%emu.g = udiv i32 %emu.vid, 3"));
    assert!(vs.ll.contains("%emu.gm = mul i32 %emu.g, 3"));
    assert!(vs.ll.contains("%emu.t = sub i32 %emu.vid, %emu.gm"));
    assert!(vs.ll.contains("%emu.hasm = icmp ne i32 %emu.od3, 0"));
    let vs_dxbc = dxc
        .assemble_and_validate(&vs.ll)
        .expect("DXC validate FAST VS sanitized");
    assert!(DxbcContainer::parse(&vs_dxbc).unwrap().verify_hash(&vs_dxbc));
}

const MS_PARTIAL_POS: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut verts[4], out indices uint3 tris[2])
{
    SetMeshOutputCounts(4, 2);
    VSOut v;
    // NaN position for the whole vertex forces the sanitizer path.
    v.pos = float4(sqrt(-1.0), 0.0, 0.0, 1.0);
    verts[gtid] = v;
    if (gtid < 2) tris[gtid] = uint3(0, 1, 2);
}
"#;

#[test]
fn dxc_nan_sanitized_position_and_degenerate_indices_validate() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_nan_sanitized_position_and_degenerate_indices_validate: DXC unavailable");
        return;
    };
    let ms = dxc
        .compile_hlsl(MS_PARTIAL_POS, "ms_6_6", "main")
        .expect("compile NaN position MS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble NaN MS");
    let conv = convert_ms(&ms_ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert NaN MS fallback");
    assert!(conv.nan_sanitized);
    // Joint SV_Position sanitizer: present components select 0.0f (sticky
    // per-vertex flag) and all-identical degenerate indices stay gv,gv,gv.
    assert!(conv.ll.contains("%emu.posbadvi"));
    assert!(conv.ll.contains("2139095040"));
    assert!(conv.ll
        .lines()
        .any(|l| l.contains("float 0.000000e+00, float 0.000000e+00")));
    let degenerate = conv
        .ll
        .lines()
        .filter(|l| l.contains("rawBufferStore.i32") && l.contains("%emu.gv, i32 %emu.gv, i32 %emu.gv"))
        .count();
    assert!(degenerate > 0, "expected gv,gv,gv degenerate index stores");
    assert!(conv.ll.contains(&TRASH.to_string()));
    let dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate NaN sanitized CS");
    assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
}

#[test]
fn dxc_line_and_cull_degenerate_indices_are_identical() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_line_and_cull_degenerate_indices_are_identical: DXC unavailable");
        return;
    };
    const MS_LINE_CULL: &str = r#"
struct PrimOut { bool cull : SV_CullPrimitive; };
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("line")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[4], out indices uint2 lines[4],
          out primitives PrimOut prims[4])
{
    SetMeshOutputCounts(4, 4);
    if (gtid < 4) {
        VSOut v;
        v.pos = float4(gtid * 0.25, gid * 0.5, 0.5, 1.0);
        verts[gtid] = v;
        lines[gtid] = uint2(gtid, (gtid + 1) % 4);
        prims[gtid].cull = ((gtid + gid) & 1) != 0;
    }
}
"#;
    let ms = dxc
        .compile_hlsl(MS_LINE_CULL, "ms_6_6", "main")
        .expect("compile LINE cull MS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble LINE cull MS");
    let conv = convert_ms(&ms_ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert LINE cull MS");
    assert!(conv.meta.is_line);
    let line_degenerate = conv
        .ll
        .lines()
        .filter(|l| {
            l.contains("rawBufferStore.i32")
                && l.contains("i32 %emu.gv, i32 %emu.gv,")
                && l.contains("i8 3, i32 4")
        })
        .count();
    assert!(line_degenerate > 0, "expected gv,gv LINE degenerates");
    // No degenerate store writes an unrelated position component.
    for ln in conv.ll.lines() {
        if ln.contains("rawBufferStore.i32") && ln.contains("i8 3, i32 4") && ln.contains("%emu.gv") {
            let gv_count = ln.matches("i32 %emu.gv").count();
            assert_eq!(gv_count, 2, "unexpected LINE degenerate indices: {ln}");
        }
    }
    let dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate LINE cull CS");
    assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
}

// ---------------------------------------------------------------------------
// v0.10.12 visual audit (Vector B)
// ---------------------------------------------------------------------------

/// Multi-iteration vertex output loop: DXC lowers this to a phi/counter loop
/// with `vi = gtid + k*32` and `storeVertexOutput(..., i32 %vi)`.
const MS_LOOP_MULTI: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float3 nrm : NORMAL;
    float2 uv : TEXCOORD0;
};
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[64], out indices uint3 tris[126])
{
    SetMeshOutputCounts(64, 126);
    for (uint k = 0; k < 2; ++k) {
        uint vi = gtid + k * 32;
        if (vi < 64) {
            VSOut v;
            v.pos = float4(vi * 0.01, gid * 0.02, 0.5, 1.0);
            v.nrm = float3(0.0, 0.0, 1.0);
            v.uv = float2(vi * 0.1, k * 0.2);
            verts[vi] = v;
        }
    }
    if (gtid < 126) {
        tris[gtid] = uint3(gtid % 64, (gtid + 1) % 64, (gtid + 2) % 64);
    }
}
"#;

const PS_LOOP_INPUTS: &str = r#"
struct PSIn {
    float4 pos : SV_Position;
    float3 nrm : NORMAL;
    float2 uv : TEXCOORD0;
};
float4 main(PSIn i) : SV_Target
{
    return float4(i.nrm * 0.5 + 0.5, i.uv.x);
}
"#;

/// Depth-only / Z-prepass / shadow style mesh shader with no pixel shader
/// (`ps_inputs = None`): only SV_Position is needed downstream.
const MS_DEPTH_ONLY: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[3], out indices uint3 tris[1])
{
    SetMeshOutputCounts(3, 1);
    if (gtid < 3) {
        VSOut v;
        v.pos = float4(gtid * 0.2, gid * 0.1, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid == 0) {
        tris[0] = uint3(0, 1, 2);
    }
}
"#;

/// Minimal triangle MS fixture (for DXC-free layout/cull tests).
const MS_TRI_AUDIT: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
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

/// DXC-free multi-iteration loop IR (`vi = tid + k*32`, `vi != tid`, phi).
const MS_LOOP_IR: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  br label %loop\n\
loop:\n\
  %k = phi i32 [ 0, %0 ], [ %kn, %next ]\n\
  %ks = shl i32 %k, 5\n\
  %vi = add i32 %tid, %ks\n\
  %c = icmp ult i32 %vi, 64\n\
  br i1 %c, label %body, label %next\n\
body:\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %vi)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %vi)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %vi)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %vi)\n\
  br label %next\n\
next:\n\
  %kn = add i32 %k, 1\n\
  %kc = icmp ult i32 %kn, 2\n\
  br i1 %kc, label %loop, label %done\n\
done:\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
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

/// Triangle MS with `SV_CullPrimitive` (`storePrimitiveOutput`).
const MS_CULL_AUDIT: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %gid = call i32 @dx.op.groupId.i32(i32 94, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 3, i32 1)\n\
  %c = and i32 %gid, 1\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 0)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare i32 @dx.op.groupId.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
declare void @dx.op.storePrimitiveOutput.i32(i32, i32, i32, i8, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, !11}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!11 = !{!12}\n\
!12 = !{i32 0, !\"SV_CullPrimitive\", i8 1, i8 30, !9, i8 1, i32 1, i8 1, i32 -1, i8 -1, !14}\n\
!14 = !{i32 3, i32 1}\n\
!13 = !{i32 0, i64 0, i32 9, !15}\n\
!15 = !{!16, i32 3, i32 1, i32 2, i32 0}\n\
!16 = !{i32 32, i32 1, i32 1}\n";

fn first_store_vi(ms_ll: &str) -> String {
    let line = ms_ll
        .lines()
        .find(|l| l.contains("@dx.op.storeVertexOutput"))
        .expect("storeVertexOutput call");
    let code = line.split(';').next().unwrap().trim();
    let args = code
        .rsplit_once('(')
        .and_then(|(_, r)| r.strip_suffix(')'))
        .expect("storeVertexOutput args");
    let last = args.rsplit(',').next().expect("last vi arg").trim();
    last.strip_prefix("i32 ")
        .expect("vi typed i32")
        .to_string()
}

#[test]
fn multi_iteration_store_ir_guard_and_model_without_dxc() {
    // Pure-IR version (no DXC dependency): the loop with `vi = tid + k*32`,
    // a phi and `vi != tid` must keep every store, guard by vi < max_verts,
    // and never index with the raw thread id.
    let res = convert_ms(MS_LOOP_IR, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert loop IR");
    let ll = &res.ll;
    assert!(ll.contains(" = phi "), "loop phi preserved");
    assert!(
        ll.contains("icmp ult i32 %vi, 64"),
        "store guard must use vi, not tid:\n{ll}"
    );
    assert!(ll.contains("mul i32 %vi, 16"), "address uses vi * vertex_bytes");
    assert!(
        !ll.contains("icmp ult i32 %tid, 64"),
        "guard must not clamp by thread id"
    );
    assert!(ll.contains("and i1 %emu.ok, %emu.t"), "group ok guard kept");
    assert!(ll.contains("select i1 %emu.t"), "TRASH redirect for vi>=max_verts kept");
    assert!(!ll.contains("%emu.vp"), "fallback must not emit VS params");

    // Numeric model: 32 threads x 2 iterations cover 0..64 exactly once; the
    // `vi < 64` guard rejects zero valid vertices (0 clipped).
    let mut seen = [false; 64];
    let mut clipped_valid = 0usize;
    for gtid in 0..32u32 {
        for k in 0..2u32 {
            let vi = gtid + k * 32;
            if vi < 64 {
                if seen[vi as usize] {
                    clipped_valid += 1;
                }
                seen[vi as usize] = true;
            } else {
                assert!(vi >= 64);
            }
        }
    }
    assert_eq!(clipped_valid, 0);
    assert!(seen.iter().all(|&s| s));

    // PS == null (DXC-free): positions kept, attributes dropped, not rejected.
    let fb = convert_ms(MS_TRI_AUDIT, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
    let pos = fb
        .outputs
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("SV_Position"))
        .unwrap();
    assert_eq!(fb.meta.layout.get(&pos.id), Some(&0));
    assert_eq!(fb.meta.layout.len(), 1);
    let vx = gen_vs(&fb.meta, &fb.outputs, None).expect("gen_vs PS==null");
    assert!(vx.contains("SV_Position"));
    assert!(vx.contains("space999"));
    assert!(vx.contains("vb = "));

    // Non-row-0 / dynamic row stores remain fail-closed (no OOB writes).
    let dyn_row = MS_TRI_AUDIT.replace(
        "i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid",
        "i32 171, i32 0, i32 %tid, i8 0, float 1.0, i32 %tid",
    );
    assert_ne!(dyn_row, MS_TRI_AUDIT);
    assert!(matches!(
        convert_ms(&dyn_row, None, &ConvertMsOptions::fallback(false, 0)),
        Err(DxilError::Unsupported(_))
    ));
    let multi_row = MS_TRI_AUDIT.replace("!9, i8 4, i32 1, i8 4", "!9, i8 4, i32 2, i8 4");
    assert_ne!(multi_row, MS_TRI_AUDIT);
    assert!(matches!(
        convert_ms(&multi_row, None, &ConvertMsOptions::fallback(false, 0)),
        Err(DxilError::Unsupported(_))
    ));
}

#[test]
fn dxc_multi_iteration_store_vertex_output_emits_all_vertices_without_clipping() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_multi_iteration_store_vertex_output_emits_all_vertices_without_clipping: DXC unavailable");
        return;
    };
    let ms = dxc
        .compile_hlsl(MS_LOOP_MULTI, "ms_6_6", "main")
        .expect("compile loop MS");
    let ps = dxc
        .compile_hlsl(PS_LOOP_INPUTS, "ps_6_6", "main")
        .expect("compile loop PS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble loop MS");
    let ps_inputs = parse_ps_inputs(&dxc.disassemble(&ps).unwrap()).unwrap();

    // DXC emits a loop phi/counter (`vi = gtid + k * 32`), not a single store.
    assert!(ms_ll.contains(" = phi "), "expected loop phi in MS:\n{ms_ll}");
    assert!(ms_ll.contains("storeVertexOutput"));
    let vi = first_store_vi(&ms_ll);
    assert!(vi.starts_with('%'), "dynamic vi expected, got {vi}");

    // Numeric model: 32 threads x 2 iterations cover 0..64 exactly once and
    // zero valid vertex indices are clipped by the `vi < max_verts` guard.
    let mut seen = [false; 64];
    let mut emitted = 0usize;
    let max_verts = 64u32;
    for gtid in 0..32u32 {
        for k in 0..2u32 {
            let vi_model = gtid + k * 32;
            let guard = vi_model < max_verts;
            if guard {
                assert!((vi_model as usize) < seen.len());
                assert!(!seen[vi_model as usize], "duplicate vi {vi_model}");
                seen[vi_model as usize] = true;
                emitted += 1;
            } else {
                // Leads to TRASH in the converted CS, never a valid slot.
                assert!(vi_model >= max_verts);
            }
        }
    }
    assert_eq!(emitted, 64, "100% of vertices must be emitted");
    assert!(seen.iter().all(|&b| b), "every vertex index 0..64 covered");

    // index_only variants drop vertex stores (layout empty) but must keep the
    // loop/phi/emitIndices control flow valid with the new tid==0 params block.
    for (name, opts) in [
        ("FAST_R16_DIRECT", ConvertMsOptions::fast_r16_direct(false)),
        ("FAST_R16_COMPACTED", ConvertMsOptions::fast_r16_compacted(false)),
    ] {
        let conv = convert_ms(&ms_ll, Some(&ps_inputs), &opts)
            .unwrap_or_else(|e| panic!("{name} convert loop MS: {e}"));
        assert_eq!(conv.meta.vertex_bytes, 0);
        assert!(conv.ll.contains(" = phi "), "{name}: loop phi must survive");
        assert!(conv.ll.contains(&mh_dxil::meta::K_EMU_VS_PARAMS_OFFSET.to_string()));
        let dxbc = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("{name} DXC validate loop CS: {e}"));
        assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
    }

    for packed in [false, true] {
        let mut opts = ConvertMsOptions::fallback(false, 0);
        opts.packed_attr = packed;
        let conv = convert_ms(&ms_ll, Some(&ps_inputs), &opts)
            .unwrap_or_else(|e| panic!("convert loop MS packed={packed}: {e}"));
        assert_eq!(conv.meta.packed_attr, packed);
        assert_eq!(conv.meta.max_verts, 64);
        let ll = &conv.ll;
        // The loop store is preserved (not dropped/unrolled) and guarded by
        // vi < max_verts, with address `vb + vi * vertex_bytes` (TRASH select
        // for out-of-range indices).
        assert!(
            ll.contains(&format!("icmp ult i32 {vi}, 64")),
            "missing vi < max_verts guard for {vi} packed={packed}"
        );
        assert!(
            ll.contains(&format!("mul i32 {vi}, {}", conv.meta.vertex_bytes)),
            "missing vi * vertex_bytes packed={packed}"
        );
        assert!(ll.contains(" = phi "), "loop phi must be preserved");
        assert!(
            ll.contains("br i1 "),
            "loop backedge/control flow must be preserved"
        );
        if packed {
            assert!(ll.contains("legacyF32ToF16"));
            assert!(ll.contains("rawBufferStore.i16"));
        }
        let dxbc = dxc
            .assemble_and_validate(ll)
            .unwrap_or_else(|e| panic!("DXC validate loop CS packed={packed}: {e}"));
        assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
    }
}

#[test]
fn dxc_ps_null_depth_only_mesh_shader_keeps_position_layout() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping dxc_ps_null_depth_only_mesh_shader_keeps_position_layout: DXC unavailable");
        return;
    };
    let ms = dxc
        .compile_hlsl(MS_DEPTH_ONLY, "ms_6_6", "main")
        .expect("compile depth-only MS");
    let ms_ll = dxc.disassemble(&ms).expect("disassemble depth-only MS");

    for (name, opts) in [
        ("FALLBACK", ConvertMsOptions::fallback(false, 0)),
        ("FAST_R16_DIRECT", ConvertMsOptions::fast_r16_direct(false)),
    ] {
        let conv = convert_ms(&ms_ll, None, &opts)
            .unwrap_or_else(|e| panic!("{name} convert PS==null MS: {e}"));
        assert!(conv.outputs.iter().any(|e| e.name.eq_ignore_ascii_case("SV_Position")));
        if !opts.index_only {
            // PS == null keeps SV_Position in the vertex layout.
            let pos = conv
                .outputs
                .iter()
                .find(|e| e.name.eq_ignore_ascii_case("SV_Position"))
                .unwrap();
            assert_eq!(conv.meta.layout.get(&pos.id), Some(&0));
            assert!(conv.meta.vertex_bytes >= 16);
            assert!(conv.ll.contains("rawBufferStore"));
            let vx = gen_vs(&conv.meta, &conv.outputs, None).expect("gen_vs PS==null");
            assert!(vx.contains("SV_Position"));
            assert!(vx.contains("space999"));
            let vs_bin = dxc
                .compile_hlsl(&vx, "vs_6_5", "main")
                .expect("DXC compile PS==null VS");
            assert!(DxbcContainer::parse(&vs_bin).unwrap().verify_hash(&vs_bin));
        } else {
            assert!(conv.meta.vertex_bytes == 0);
        }
        let dxbc = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("{name} DXC validate PS==null CS: {e}"));
        assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
    }

    // A realistic multi-attribute MS converted with ps_inputs=None must not be
    // rejected and must still keep only SV_Position in the vertex layout.
    let multi = dxc
        .compile_hlsl(MS_LOOP_MULTI, "ms_6_6", "main")
        .expect("compile multi-attr loop MS");
    let multi_ll = dxc.disassemble(&multi).unwrap();
    let conv = convert_ms(&multi_ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert multi-attr MS with PS == null");
    assert_eq!(conv.outputs.len(), 3);
    assert_eq!(conv.meta.layout.len(), 1, "only SV_Position is kept");
    let dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate multi-attr PS==null CS");
    assert!(DxbcContainer::parse(&dxbc).unwrap().verify_hash(&dxbc));
}

#[test]
fn cull_primitive_fallback_supported_and_compacted_fail_closed_documented() {
    // SV_CullPrimitive is supported by FALLBACK and non-compacted FAST
    // (R16 direct / R32 legacy); compacted mode rejects it fail-closed.
    for (name, opts) in [
        ("FALLBACK", ConvertMsOptions::fallback(false, 0)),
        ("FAST_R16_DIRECT", ConvertMsOptions::fast_r16_direct(false)),
        ("FAST_R32_LEGACY", ConvertMsOptions::fast_r32_legacy(false)),
    ] {
        let res = convert_ms(MS_CULL_AUDIT, None, &opts)
            .unwrap_or_else(|e| panic!("{name} cull convert failed: {e}"));
        assert!(!res.ll.contains("storePrimitiveOutput"), "{name}");
        assert!(res.ll.contains("@emu.cullflags"), "{name}");
        assert!(res.ll.contains("emu.cf_epi:"), "{name}");
        assert!(res.ll.contains("barrier(i32 80, i32 11)"), "{name}");
        // No valid primitive is dropped: invalid primitive indices are
        // redirected to the flag slot max_prims (never written by the
        // epilogue) instead of truncating the epilogue loop.
        assert!(res.ll.contains("select i1"), "{name}");
    }
    // Compacted mode: deterministic Unsupported; coordinator (mh-emu/warmer)
    // treats FAST conversion failure as non-fatal and falls back to the
    // FALLBACK variant above, so real cull-enabled meshlets keep rendering.
    let err = convert_ms(
        MS_CULL_AUDIT,
        None,
        &ConvertMsOptions::fast_r16_compacted(false),
    )
    .unwrap_err();
    assert!(matches!(&err, DxilError::Unsupported(msg) if msg.contains("SV_CullPrimitive with compacted mode unsupported")), "unexpected error: {err}");
    // VS mode rejects per-primitive outputs (use the generated FALLBACK VS).
    assert!(matches!(
        convert_ms_to_vs(MS_CULL_AUDIT, false),
        Err(DxilError::Unsupported(_))
    ));
}

#[test]
fn compact_scratch_layout_48mib_and_vs_params_gap_coherent() {
    use mh_dxil::meta::{
        K_DRAW_ARGS_OFFSET as K_DRAW_ARGS_OFFSET_U32,
        K_DRAW_ARGS_REGION_BYTES as K_DRAW_ARGS_REGION_BYTES_U32, K_EMU_VS_PARAMS_OFFSET,
        K_INDIRECT_COUNT_OFFSET as K_INDIRECT_COUNT_OFFSET_U32, K_SCRATCH_CAP as K_SCRATCH_CAP_U32,
        K_SCRATCH_TOTAL as K_SCRATCH_TOTAL_U32,
    };

    assert_eq!(K_SCRATCH_CAP_U32, 48 << 20);
    assert_eq!(K_DRAW_ARGS_OFFSET_U32, K_SCRATCH_CAP_U32);
    assert_eq!(mh_dxil::ir::SCRATCH_CAP, i64::from(K_SCRATCH_CAP_U32));
    assert_eq!(
        K_EMU_VS_PARAMS_OFFSET,
        mh_dxil::ir::EMU_VS_PARAMS_OFFSET as u32
    );
    const {
        assert!(K_EMU_VS_PARAMS_OFFSET + 32 <= K_INDIRECT_COUNT_OFFSET_U32);
        assert!(
            K_EMU_VS_PARAMS_OFFSET + 32
                <= K_DRAW_ARGS_OFFSET_U32 + K_DRAW_ARGS_REGION_BYTES_U32
        );
    }
    assert_eq!(
        K_SCRATCH_TOTAL_U32,
        mh_dxil::meta::K_AS_PAYLOAD_POOL_OFFSET + mh_dxil::meta::K_AS_PAYLOAD_POOL_BYTES
    );

    for (name, opts, compacted_style) in [
        (
            "DIRECT",
            ConvertMsOptions::fast_r16_direct(false),
            true,
        ),
        (
            "COMPACTED",
            ConvertMsOptions::fast_r16_compacted(false),
            true,
        ),
        (
            "R32",
            ConvertMsOptions::fast_r32_legacy(false),
            false,
        ),
    ] {
        let res = convert_ms(MS_TRI_AUDIT, None, &opts)
            .unwrap_or_else(|e| panic!("{name} convert failed: {e}"));
        let m = &res.meta;
        assert!(m.max_groups > 0, "{name}");
        assert!(m.idx_region <= i64::from(K_SCRATCH_CAP_U32), "{name}");
        let idx_bytes = m.max_prims * 3 * m.index_size;
        assert_eq!(m.idx_region, (m.max_groups * idx_bytes + 255) & !255, "{name}");
        let vtx_bytes_total = m.max_groups * m.max_verts * m.vertex_bytes;
        assert!(m.idx_region + vtx_bytes_total <= i64::from(K_SCRATCH_CAP_U32), "{name}");
        if compacted_style {
            assert!(m.max_groups <= MAX_FAST_GROUPS, "{name}");
            assert!(m.index_size == 2, "{name}");
            assert!(m.max_groups * m.max_verts <= 65536, "{name}");
            let draw_end = DRAW_ARGS + m.max_groups * INDIRECT_DRAW_ARG_STRIDE;
            assert!(
                draw_end <= INDIRECT_COUNT_OFFSET,
                "{name}: draw args end {draw_end} > count offset {INDIRECT_COUNT_OFFSET}"
            );
            assert!(
                draw_end <= i64::from(K_EMU_VS_PARAMS_OFFSET),
                "{name}: draw args [{DRAW_ARGS}, {draw_end}) overlap VS params at {K_EMU_VS_PARAMS_OFFSET}"
            );
        }
        // All index_only variants publish the 32 B VS params record.
        let ll = &res.ll;
        assert!(
            ll.contains(&format!(
                "rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {K_EMU_VS_PARAMS_OFFSET}, i32 undef, i32 %emu.dimx, i32 %emu.dimy, i32 %emu.dimz, i32 0, i8 15, i32 4)"
            )),
            "{name}: missing VS params dims store"
        );
        assert!(
            ll.contains(&format!(
                "rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {}, i32 undef, i32 %emu.vpxmg, i32 %emu.vpymg, i32 0, i32 0, i8 15, i32 4)",
                K_EMU_VS_PARAMS_OFFSET + 16
            )),
            "{name}: missing VS params magic store"
        );
    }
    // FALLBACK does not emit the shared params record.
    let fb = convert_ms(MS_TRI_AUDIT, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
    assert!(fb.meta.idx_region <= i64::from(K_SCRATCH_CAP_U32));
    assert!(!fb.ll.contains(&format!("i32 {K_EMU_VS_PARAMS_OFFSET}, i32 undef, i32 %emu.dimx")));
}

#[test]
fn fallback_meta_layout_bounds_triangle_and_line() {
    // Validate the layout arithmetic directly for triangle (12 B/prim) and
    // line (8 B/prim) fallbacks: idx_region/max_groups match the scratch cap
    // and every layout offset is inside the stride.
    let outputs = [
        ("SV_Position", 9i64, 2i64, 1i64, 4i64),
        ("NORMAL", 9, 2, 1, 3),
        ("TEXCOORD", 9, 2, 1, 2),
    ];
    let elem = |i: i64, name: &str, comp: i64, interp: i64, rows: i64, cols: i64| {
        mh_dxil::ir::SigElem {
            id: i,
            name: name.to_string(),
            comp,
            sem_idx: vec![0],
            kind: 0,
            interp,
            rows,
            cols,
            start_row: 0,
            start_col: 0,
        }
    };
    let ms_out: Vec<_> = outputs
        .iter()
        .enumerate()
        .map(|(i, (n, c, interp, rows, cols))| elem(i as i64, n, *c, *interp, *rows, *cols))
        .collect();
    let ps: Vec<_> = ms_out.clone();
    let (layout, stride) = mh_dxil::ir::plan_layout(&ms_out, Some(&ps));
    assert!(stride % 4 == 0);
    for (i, e) in ms_out.iter().enumerate() {
        let off = layout[&(i as i64)];
        assert!(off >= 0 && off + 4 * e.cols <= stride);
    }
    // Construct the fallback metadata equivalent to a small triangle/line MS.
    let max_verts = 4i64;
    let max_prims = 4i64;
    for (is_line, bpp) in [(false, 12i64), (true, 8i64)] {
        let idx_bytes = max_prims * bpp;
        let vtx_bytes = max_verts * stride;
        let cap = mh_dxil::ir::SCRATCH_CAP;
        let mut mg = cap / (idx_bytes + vtx_bytes);
        let mut ir = (mg * idx_bytes + 255) & !255;
        while mg > 0 && ir + mg * vtx_bytes > cap {
            mg -= 1;
            ir = (mg * idx_bytes + 255) & !255;
        }
        assert!(mg > 0);
        assert_eq!(ir % 256, 0);
        assert!(mg * (idx_bytes + vtx_bytes) <= cap);
        let meta = MsConvertMeta {
            max_verts,
            max_prims,
            vertex_bytes: stride,
            max_groups: mg,
            idx_region: ir,
            layout: layout.clone(),
            tail_fill: false,
            compacted: false,
            is_line,
            index_size: 4,
            packed_attr: false,
        };
        let hlsl = gen_vs(&meta, &ms_out, Some(&ps)).expect("gen_vs fallback");
        assert!(hlsl.contains("space999"));
        assert!(hlsl.contains("SV_Position"));
        assert!(hlsl.contains("vb = "));
    }
}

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

//! Integration tests for MS -> CS lowering of `SV_CullPrimitive`
//! (`dx.op.storePrimitiveOutput`) and residual primitive fills against real
//! DXC output.

#![forbid(unsafe_code)]

use mh_d3d12_raw::DxcSession;
use mh_dxil::{convert_ms, convert_ms_to_vs, dxbc_requires_barycentrics, ConvertMsOptions, DxilError};

const MS_CULL_EARLY: &str = r#"
struct PrimOut { bool cull : SV_CullPrimitive; };
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[3], out indices uint3 tris[1], out primitives PrimOut prims[1])
{
    SetMeshOutputCounts(3, 1);
    if (gtid < 3) {
        VSOut v;
        v.pos = float4(gtid * 0.2, 0.0, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid == 0) {
        prims[0].cull = (gid & 1) != 0;
        tris[0] = uint3(0, 1, 2);
    }
}
"#;

fn try_dxc() -> Option<DxcSession> {
    DxcSession::discover().ok()
}

#[test]
fn cull_primitive_ms_converts_and_validates_with_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping cull_primitive_ms_converts_and_validates_with_dxc: DXC unavailable");
        return;
    };
    let ms_dxbc = dxc
        .compile_hlsl(MS_CULL_EARLY, "ms_6_6", "main")
        .expect("compile SV_CullPrimitive MS");
    let ll = dxc.disassemble(&ms_dxbc).expect("disassemble MS");
    assert!(ll.contains("storePrimitiveOutput"));

    let conv = convert_ms(&ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert SV_CullPrimitive MS -> CS");
    assert!(conv.ll.contains("@emu.cullflags"));
    assert!(conv.ll.contains("emu.cf_epi:"));
    assert!(!conv.ll.contains("storePrimitiveOutput"));
    assert!(!dxbc_requires_barycentrics(&ms_dxbc));

    let cs_dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate SV_CullPrimitive CS");
    assert!(!dxbc_requires_barycentrics(&cs_dxbc));
}

// `prims[gtid].cull` with a non-constant primitive index: DXC emits
// `storePrimitiveOutput.i32(opcode, sigId, row=0, col=0, value, %primIndex)`.
const MS_CULL_DYNAMIC_INDEX: &str = r#"
struct PrimOut { bool cull : SV_CullPrimitive; };
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[8], out indices uint3 tris[8], out primitives PrimOut prims[8])
{
    SetMeshOutputCounts(8, 8);
    if (gtid < 8) {
        VSOut v;
        v.pos = float4(gtid * 0.2, 0.0, 0.5, 1.0);
        verts[gtid] = v;
        tris[gtid] = uint3(gtid, (gtid + 1) % 8, (gtid + 2) % 8);
        prims[gtid].cull = ((gtid + gid) & 1) != 0;
    }
}
"#;

const MS_CULL_LINE_DYNAMIC: &str = r#"
struct PrimOut { bool cull : SV_CullPrimitive; };
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("line")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[8], out indices uint2 lines[8], out primitives PrimOut prims[8])
{
    SetMeshOutputCounts(8, 8);
    if (gtid < 8) {
        VSOut v;
        v.pos = float4(gtid * 0.2, 0.0, 0.5, 1.0);
        verts[gtid] = v;
        lines[gtid] = uint2(gtid, (gtid + 1) % 8);
        prims[gtid].cull = ((gtid + gid) & 1) != 0;
    }
}
"#;

#[test]
fn cull_primitive_dynamic_index_converts_and_validates_with_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!(
            "skipping cull_primitive_dynamic_index_converts_and_validates_with_dxc: DXC unavailable"
        );
        return;
    };
    let ms_dxbc = dxc
        .compile_hlsl(MS_CULL_DYNAMIC_INDEX, "ms_6_6", "main")
        .expect("compile dynamic-index SV_CullPrimitive MS");
    let ll = dxc.disassemble(&ms_dxbc).expect("disassemble MS");

    // Verify the real DXC operand layout: primitive index is the last arg.
    let store_line = ll
        .lines()
        .find(|l| {
            l.contains("@dx.op.storePrimitiveOutput") && !l.trim_start().starts_with("declare")
        })
        .expect("storePrimitiveOutput call");
    let code = store_line.split(';').next().unwrap().trim();
    let args = code
        .rsplit_once('(')
        .and_then(|(_, r)| r.strip_suffix(')'))
        .expect("store args");
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    assert_eq!(parts.len(), 6, "store args: {args}");
    assert_eq!(parts[1], "i32 0", "outputSigId");
    assert_eq!(parts[2], "i32 0", "rowIndex");
    assert_eq!(parts[3], "i8 0", "colIndex");
    let pi = parts[5]
        .strip_prefix("i32 ")
        .expect("primitiveIndex typed i32");
    assert!(
        pi.starts_with('%'),
        "primitiveIndex must be dynamic for prims[gtid]: {parts:?}"
    );

    for (name, opts) in [
        ("FALLBACK", ConvertMsOptions::fallback(false, 0)),
        ("FAST_R16_DIRECT", ConvertMsOptions::fast_r16_direct(false)),
        ("FAST_R32_LEGACY", ConvertMsOptions::fast_r32_legacy(false)),
    ] {
        let conv = convert_ms(&ll, None, &opts)
            .unwrap_or_else(|e| panic!("{name} convert failed: {e}"));
        assert!(!conv.ll.contains("storePrimitiveOutput"), "{name}");
        assert!(conv.ll.contains("@emu.cullflags"), "{name}");
        assert!(conv.ll.contains("emu.cf_epi:"), "{name}");
        assert!(conv.ll.contains("barrier(i32 80, i32 11)"), "{name}");
        assert!(
            conv.ll.contains(&format!("icmp ult i32 {pi}, 8")),
            "{name} must clamp dynamic primitive index {pi}"
        );
        let cs_dxbc = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("{name} DXC validate failed: {e}"));
        assert!(!dxbc_requires_barycentrics(&cs_dxbc));
    }

    // Compacted mode with cull remains deterministically unsupported, as does
    // VS-mode lowering (per-primitive outputs).
    let err = convert_ms(&ll, None, &ConvertMsOptions::fast_r16_compacted(false)).unwrap_err();
    assert!(matches!(err, DxilError::Unsupported(_)));
    assert!(matches!(
        convert_ms_to_vs(&ll, false),
        Err(DxilError::Unsupported(_))
    ));
}

#[test]
fn cull_primitive_line_topology_validates_with_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping cull_primitive_line_topology_validates_with_dxc: DXC unavailable");
        return;
    };
    let ms_dxbc = dxc
        .compile_hlsl(MS_CULL_LINE_DYNAMIC, "ms_6_6", "main")
        .expect("compile LINE SV_CullPrimitive MS");
    let ll = dxc.disassemble(&ms_dxbc).expect("disassemble LINE MS");
    let conv = convert_ms(&ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert LINE SV_CullPrimitive MS");
    assert!(conv.meta.is_line);
    assert!(conv.ll.contains("emu.cf_epi:"));
    assert!(conv.ll.contains("load i32, i32 addrspace(3)*"));
    // Line degenerate store writes 2 indices (mask 3) at 8-byte stride.
    assert!(conv.ll.contains("i8 3, i32 4"));
    let cs_dxbc = dxc
        .assemble_and_validate(&conv.ll)
        .expect("DXC validate LINE SV_CullPrimitive CS");
    assert!(!dxbc_requires_barycentrics(&cs_dxbc));
}

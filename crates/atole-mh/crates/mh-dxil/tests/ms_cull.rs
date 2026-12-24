//! Integration tests for MS -> CS lowering of `SV_CullPrimitive`
//! (`dx.op.storePrimitiveOutput`) and residual primitive fills against real
//! DXC output.

#![forbid(unsafe_code)]

use mh_d3d12_raw::DxcSession;
use mh_dxil::{
    convert_ms, dxbc_requires_barycentrics, ConvertMsOptions,
};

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

//! Integration test: unguarded `emitIndices` must be bounded by the latest
//! `SetMeshOutputCounts` primitive count in both direct and compacted paths.

#![forbid(unsafe_code)]

use mh_d3d12_raw::DxcSession;
use mh_dxil::dxbc::DxbcContainer;
use mh_dxil::{convert_ms, ConvertMsOptions};

const MS_UNGUARDED_TRI: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut verts[4], out indices uint3 tris[8])
{
    SetMeshOutputCounts(3, 1);
    if (gtid < 4) {
        VSOut v;
        v.pos = float4(gtid * 0.2, 0.0, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 8) {
        tris[gtid] = uint3(0, 1, 2);
    }
}
"#;

const MS_UNGUARDED_LINE: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(32, 1, 1)]
[outputtopology("line")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut verts[4], out indices uint2 lines[8])
{
    SetMeshOutputCounts(3, 1);
    if (gtid < 4) {
        VSOut v;
        v.pos = float4(gtid * 0.2, 0.0, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 8) {
        lines[gtid] = uint2(gtid & 3, (gtid + 1) & 3);
    }
}
"#;

fn try_dxc() -> Option<DxcSession> {
    DxcSession::discover().ok()
}

#[test]
fn unguarded_emit_indices_bounded_and_validated_by_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping unguarded_emit_indices_bounded_and_validated_by_dxc: DXC unavailable");
        return;
    };
    let ms_dxbc = dxc
        .compile_hlsl(MS_UNGUARDED_TRI, "ms_6_6", "main")
        .expect("compile unguarded MS");
    let ll = dxc.disassemble(&ms_dxbc).expect("disassemble MS");

    for (name, opts) in [
        ("FALLBACK", ConvertMsOptions::fallback(false, 0)),
        ("FAST_R16_DIRECT", ConvertMsOptions::fast_r16_direct(false)),
        ("COMPACTED", ConvertMsOptions::fast_r16_compacted(false)),
    ] {
        let conv = convert_ms(&ll, None, &opts)
            .unwrap_or_else(|e| panic!("{name} convert failed: {e}"));
        assert!(conv.ll.contains("%emu.primbound"));
        assert!(conv.ll.contains("load i32, i32* %emu.primbound"));
        assert!(
            conv.ll
                .lines()
                .any(|l| l.contains("icmp ult i32 %") && l.contains(", 8")),
            "{name} must clamp primitive index to max_prims"
        );
        if name == "FAST_R16_DIRECT" {
            assert_eq!(conv.meta.index_size, 2);
            assert!(conv.ll.contains("rawBufferStore.i16"));
        }
        if name == "COMPACTED" {
            assert!(
                !conv.ll.contains("waveAllOp(i32 135, i1 true)"),
                "compacted waveAllOp must use the bounded lane predicate"
            );
            assert!(
                conv.ll.contains("wavePrefixOp(i32 136, i1 true)"),
                "compacted lead election must stay on active lanes"
            );
        }
        let cs = dxc
            .assemble_and_validate(&conv.ll)
            .unwrap_or_else(|e| panic!("{name} DXC validate failed: {e}"));
        assert!(DxbcContainer::parse(&cs).unwrap().verify_hash(&cs));
    }

    // LINE topology is FALLBACK-only and must use the same bound guard with a
    // 2-index (mask 3) store.
    let line_dxbc = dxc
        .compile_hlsl(MS_UNGUARDED_LINE, "ms_6_6", "main")
        .expect("compile unguarded LINE MS");
    let line_ll = dxc.disassemble(&line_dxbc).expect("disassemble LINE MS");
    let line_conv = convert_ms(&line_ll, None, &ConvertMsOptions::fallback(false, 0))
        .expect("convert unguarded LINE MS");
    assert!(line_conv.meta.is_line);
    assert!(line_conv.ll.contains("load i32, i32* %emu.primbound"));
    assert!(line_conv.ll.contains("icmp ult i32 %"));
    assert!(line_conv.ll.contains("i8 3, i32 4"));
    let line_cs = dxc
        .assemble_and_validate(&line_conv.ll)
        .expect("DXC validate guarded LINE CS");
    assert!(DxbcContainer::parse(&line_cs).unwrap().verify_hash(&line_cs));
}

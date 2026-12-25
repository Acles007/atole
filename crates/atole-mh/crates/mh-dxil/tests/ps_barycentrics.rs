//! Integration tests for unused `SV_Barycentrics` pixel shader sanitization
//! against real DXC output.

#![forbid(unsafe_code)]

use mh_d3d12_raw::DxcSession;
use mh_dxil::{dxbc_requires_barycentrics, sanitize_ps_barycentrics_ll, PsBarycentricsSanitize};

const PS_UNUSED_BARY: &str = r#"
float4 main(float4 pos : SV_Position, float3 b : SV_Barycentrics) : SV_Target
{
    return float4(1, 0, 0, 1);
}
"#;

const PS_USED_BARY: &str = r#"
float4 main(float4 pos : SV_Position, float3 b : SV_Barycentrics) : SV_Target
{
    return float4(b, 1);
}
"#;

// Same ordering, but also uses interpolation-evaluation ops on an input that
// appears after `SV_Barycentrics` (so its input signature id must be remapped).
const PS_UNUSED_BARY_MIDDLE_EVAL: &str = r#"
struct PSIn {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    float3 b : SV_Barycentrics;
    float4 col : COLOR0;
};
float4 main(PSIn i, uint sid : SV_SampleIndex) : SV_Target
{
    float4 c = EvaluateAttributeCentroid(i.col);
    float4 s = EvaluateAttributeAtSample(i.col, sid);
    return float4(i.uv.x, c.g, s.b, 1.0);
}
"#;
const PS_UNUSED_BARY_MIDDLE: &str = r#"
struct PSIn {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    float3 b : SV_Barycentrics;
    float4 col : COLOR0;
};
float4 main(PSIn i) : SV_Target
{
    return float4(i.uv.x, i.col.g, i.col.b, 1.0);
}
"#;

fn try_dxc() -> Option<DxcSession> {
    DxcSession::discover().ok()
}

#[test]
fn sanitize_unused_barycentrics_ps_roundtrips_through_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping sanitize_unused_barycentrics_ps_roundtrips_through_dxc: DXC unavailable");
        return;
    };

    let unused_dxbc = dxc
        .compile_hlsl(PS_UNUSED_BARY, "ps_6_6", "main")
        .expect("compile unused-barycentrics PS");
    assert!(
        dxbc_requires_barycentrics(&unused_dxbc),
        "DXC should mark the unused-barycentrics PS as requiring barycentrics"
    );

    let ll = dxc.disassemble(&unused_dxbc).expect("disassemble PS");
    let sanitized = sanitize_ps_barycentrics_ll(&ll).expect("sanitize LL");
    let PsBarycentricsSanitize::Sanitized(new_ll) = sanitized else {
        panic!("expected Sanitized, got {sanitized:?}");
    };
    {
        use mh_dxil::ir::{entry_info_of, md_ref, parse_sig_elements, IrModule};
        let m = IrModule::parse(&new_ll);
        let ei = entry_info_of(&m).unwrap();
        let elems = parse_sig_elements(&m, md_ref(&ei.sig[0])).unwrap();
        assert!(elems
            .iter()
            .all(|e| !e.name.eq_ignore_ascii_case("SV_Barycentrics")));
    }

    let validated = dxc
        .assemble_and_validate(&new_ll)
        .expect("sanitized PS must assemble and validate");
    assert!(
        !dxbc_requires_barycentrics(&validated),
        "sanitized PS must no longer require barycentrics in SFI0"
    );

    // Idempotent on the already-sanitized text.
    assert_eq!(
        sanitize_ps_barycentrics_ll(&new_ll).unwrap(),
        PsBarycentricsSanitize::NotBarycentric
    );
}

#[test]
fn sanitize_middle_barycentrics_reindexes_load_inputs_and_validates_with_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!(
            "skipping sanitize_middle_barycentrics_reindexes_load_inputs_and_validates_with_dxc: DXC unavailable"
        );
        return;
    };

    let dxbc = dxc
        .compile_hlsl(PS_UNUSED_BARY_MIDDLE, "ps_6_6", "main")
        .expect("compile middle-barycentrics PS");
    assert!(dxbc_requires_barycentrics(&dxbc));
    let ll = dxc.disassemble(&dxbc).expect("disassemble PS");

    {
        use mh_dxil::ir::{entry_info_of, md_ref, parse_sig_elements, IrModule};
        let m = IrModule::parse(&ll);
        let ei = entry_info_of(&m).unwrap();
        let elems = parse_sig_elements(&m, md_ref(&ei.sig[0])).unwrap();
        let names: Vec<&str> = elems.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["SV_Position", "TEXCOORD", "SV_Barycentrics", "COLOR"]);
        assert_eq!(elems[2].id, 2);
        assert_eq!(elems[3].id, 3);
        assert!(ll.contains("@dx.op.loadInput.f32(i32 4, i32 3,"));
    }

    let sanitized = sanitize_ps_barycentrics_ll(&ll).expect("sanitize LL");
    let PsBarycentricsSanitize::Sanitized(new_ll) = sanitized else {
        panic!("expected Sanitized, got {sanitized:?}");
    };
    assert!(
        !new_ll.contains("@dx.op.loadInput.f32(i32 4, i32 3,"),
        "old COLOR input id 3 must be rewritten"
    );
    assert!(
        new_ll.contains("@dx.op.loadInput.f32(i32 4, i32 2,"),
        "COLOR input id must be remapped to 2"
    );
    {
        use mh_dxil::ir::{entry_info_of, md_ref, parse_sig_elements, IrModule};
        let m = IrModule::parse(&new_ll);
        let ei = entry_info_of(&m).unwrap();
        let elems = parse_sig_elements(&m, md_ref(&ei.sig[0])).unwrap();
        let pairs: Vec<(i64, &str)> = elems.iter().map(|e| (e.id, e.name.as_str())).collect();
        assert_eq!(
            pairs,
            vec![(0, "SV_Position"), (1, "TEXCOORD"), (2, "COLOR")]
        );
    }

    let validated = dxc
        .assemble_and_validate(&new_ll)
        .expect("sanitized middle-barycentrics PS must assemble and validate");
    assert!(!dxbc_requires_barycentrics(&validated));

    // Idempotent on the already-sanitized text.
    assert_eq!(
        sanitize_ps_barycentrics_ll(&new_ll).unwrap(),
        PsBarycentricsSanitize::NotBarycentric
    );
}

#[test]
fn sanitize_middle_barycentrics_rewrites_eval_input_ids_with_dxc() {
    let Some(dxc) = try_dxc() else {
        eprintln!(
            "skipping sanitize_middle_barycentrics_rewrites_eval_input_ids_with_dxc: DXC unavailable"
        );
        return;
    };
    let dxbc = dxc
        .compile_hlsl(PS_UNUSED_BARY_MIDDLE_EVAL, "ps_6_6", "main")
        .expect("compile eval-middle-barycentrics PS");
    assert!(dxbc_requires_barycentrics(&dxbc));
    let ll = dxc.disassemble(&dxbc).expect("disassemble eval PS");
    assert!(
        ll.contains("@dx.op.evalCentroid.f32(i32 89, i32 3,"),
        "COLOR input after barycentrics must be signature id 3"
    );
    assert!(
        ll.contains("@dx.op.evalSampleIndex.f32(i32 88, i32 3,"),
        "COLOR input after barycentrics must be signature id 3"
    );

    let sanitized = sanitize_ps_barycentrics_ll(&ll).expect("sanitize eval LL");
    let PsBarycentricsSanitize::Sanitized(new_ll) = sanitized else {
        panic!("expected Sanitized, got {sanitized:?}");
    };
    assert!(new_ll.contains("@dx.op.evalCentroid.f32(i32 89, i32 2,"));
    assert!(new_ll.contains("@dx.op.evalSampleIndex.f32(i32 88, i32 2,"));
    assert!(!new_ll.contains("@dx.op.evalCentroid.f32(i32 89, i32 3,"));
    assert!(!new_ll.contains("@dx.op.evalSampleIndex.f32(i32 88, i32 3,"));

    let validated = dxc
        .assemble_and_validate(&new_ll)
        .expect("sanitized eval PS must assemble and validate");
    assert!(!dxbc_requires_barycentrics(&validated));
}

#[test]
fn used_barycentrics_ps_is_reported_as_used() {
    let Some(dxc) = try_dxc() else {
        eprintln!("skipping used_barycentrics_ps_is_reported_as_used: DXC unavailable");
        return;
    };

    let used_dxbc = dxc
        .compile_hlsl(PS_USED_BARY, "ps_6_6", "main")
        .expect("compile used-barycentrics PS");
    assert!(
        dxbc_requires_barycentrics(&used_dxbc),
        "DXC should mark the barycentrics-reading PS as requiring barycentrics"
    );
    let ll = dxc.disassemble(&used_dxbc).expect("disassemble used PS");
    assert_eq!(
        sanitize_ps_barycentrics_ll(&ll).unwrap(),
        PsBarycentricsSanitize::Used
    );
}

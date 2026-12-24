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

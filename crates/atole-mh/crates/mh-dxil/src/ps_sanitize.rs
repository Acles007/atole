//! Pixel shader `SV_Barycentrics` sanitization for non-barycentric devices.
//!
//! Some DXC-compiled pixel shaders declare an `SV_Barycentrics` input in
//! their input signature (and therefore set `SFI0` bit `0x0002_0000` /
//! `D3D_SHADER_REQUIRES_BARYCENTRICS`) even though the shader body never
//! reads that input. Devices that do not support barycentric interpolation
//! (e.g. Pascal GTX 1060) reject such a shader in
//! `ID3D12Device::CreatePixelShader` with `E_INVALIDARG`
//! ("Shader uses Barycentrics, but the device does not support this.").
//!
//! This module removes the unused `SV_Barycentrics` signature element(s) from
//! the entry point's input signature and clears the matching shader-flag bit
//! (`0x0040_0000`) from the entry point properties metadata so that
//! `IDxcAssembler` / `IDxcValidator` accept the rewritten IR and the resulting
//! `SFI0` chunk no longer requests barycentrics. The binary ABI and all other
//! metadata/instructions are left untouched.

use std::collections::BTreeSet;

use crate::dxbc::{parse_sfi0, DxbcContainer, SFI0_REQUIRES_BARYCENTRICS};
use crate::ir::{entry_info_of, md_items, md_ref, parse_int, parse_sig_elements, IrModule};
use crate::DxilError;

/// Shader property flag bit requiring barycentrics (`ShaderFeatureInfo`).
pub const SHADER_FLAG_BARYCENTRICS: i64 = 0x0040_0000;

/// Outcome of attempting to sanitize an unused `SV_Barycentrics` input on a
/// pixel shader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PsBarycentricsSanitize {
    /// The pixel shader does not declare `SV_Barycentrics`.
    NotBarycentric,
    /// Declares `SV_Barycentrics` and the shader actually reads it
    /// (`loadInput` on that signature id or `attributeAtVertex`): rewriting is
    /// not safe.
    Used,
    /// Removed the unused `SV_Barycentrics` input element(s) and cleared the
    /// barycentrics shader flag. The new LL text is ready to assemble.
    Sanitized(String),
}

/// Detects the `SV_Barycentrics` requirement directly from a DXBC container
/// via the `SFI0` bit `0x0002_0000` (`D3D_SHADER_REQUIRES_BARYCENTRICS`).
///
/// Any parse failure (malformed container, missing `SFI0`, short chunk)
/// conservatively reports `false` without panicking.
pub fn dxbc_requires_barycentrics(dxbc: &[u8]) -> bool {
    let Ok(container) = DxbcContainer::parse(dxbc) else {
        return false;
    };
    let Some(sfi0) = container.find_part(b"SFI0") else {
        return false;
    };
    parse_sfi0(sfi0)
        .map(|flags| (flags & SFI0_REQUIRES_BARYCENTRICS) != 0)
        .unwrap_or(false)
}

/// Extracts the quoted semantic name from a metadata signature element tuple
/// (`!{i32 id, !"NAME", ...}`).
fn element_name(items: &[String]) -> Option<&str> {
    let raw = items.get(1)?.trim();
    let rest = raw.strip_prefix('!')?.trim_start();
    let unquoted = rest.strip_prefix('"')?.strip_suffix('"')?;
    Some(unquoted)
}

/// Returns `Some(id)` when `code` is a `@dx.op.loadInput.*` call with a
/// literal i32 input signature id, `Some(None)` when it is a call whose id
/// argument is not a literal (conservatively unknown), and `None` when the
/// line is not a loadInput call (e.g. a declaration).
fn load_input_id(code: &str) -> Option<Option<i64>> {
    let pos = code.find("@dx.op.loadInput.")?;
    let after = &code[pos..];
    let open = after.find('(')?;
    let rest = &after[open + 1..];
    let close = rest.find(')')?;
    let args: Vec<&str> = rest[..close].split(',').map(|s| s.trim()).collect();
    // args[0] = opcode (i32 4), args[1] = input signature id.
    let id_arg = *args.get(1)?;
    let Some(lit) = id_arg.strip_prefix("i32 ") else {
        // Declaration parameter list (`i32, i32, ...`) has no literal.
        return None;
    };
    match lit.trim().parse::<i64>() {
        Ok(id) => Some(Some(id)),
        Err(_) => Some(None),
    }
}

/// Attempts to remove an unused `SV_Barycentrics` input signature element from
/// a pixel shader LLVM 3.7 IR text and clear the barycentrics shader flag.
///
/// Returns:
/// - [`PsBarycentricsSanitize::NotBarycentric`] when no input signature
///   element is named `SV_Barycentrics` (case-insensitive),
/// - [`PsBarycentricsSanitize::Used`] when any such element id is read by a
///   `@dx.op.loadInput.*` call, when any `@dx.op.loadInput.*` call has a
///   non-literal id argument, or when the module references
///   `@dx.op.attributeAtVertex`,
/// - [`PsBarycentricsSanitize::Sanitized`] with the rewritten LL when all
///   declared `SV_Barycentrics` elements are unused,
/// - `InvalidIr` when the entry point or shader properties metadata is
///   missing/malformed; the input text is never mutated in that case.
pub fn sanitize_ps_barycentrics_ll(ps_ll: &str) -> Result<PsBarycentricsSanitize, DxilError> {
    let mut m = IrModule::parse(ps_ll);
    let ei = entry_info_of(&m)?;
    let input_list_ref = md_ref(&ei.sig[0]);
    let elems = parse_sig_elements(&m, input_list_ref)?;
    let bary_ids: BTreeSet<i64> = elems
        .iter()
        .filter(|e| e.name.eq_ignore_ascii_case("SV_Barycentrics"))
        .map(|e| e.id)
        .collect();
    if bary_ids.is_empty() {
        return Ok(PsBarycentricsSanitize::NotBarycentric);
    }

    // Usage scan: any loadInput of a barycentrics id or any attributeAtVertex
    // (which may sample barycentrics implicitly) blocks sanitization.
    for raw in &m.lines {
        let code = raw.split(';').next().unwrap_or(raw);
        if code.contains("@dx.op.attributeAtVertex") {
            return Ok(PsBarycentricsSanitize::Used);
        }
        if let Some(id) = load_input_id(code) {
            match id {
                Some(id) if bary_ids.contains(&id) => {
                    return Ok(PsBarycentricsSanitize::Used);
                }
                None => {
                    // Non-literal input id: cannot prove it does not read
                    // SV_Barycentrics.
                    return Ok(PsBarycentricsSanitize::Used);
                }
                Some(_) => {}
            }
        }
    }

    // Validate signature list metadata before modifying anything.
    let list_ref = input_list_ref
        .ok_or_else(|| DxilError::InvalidIr("input signature list reference missing".into()))?;
    let list_items = md_items(m.md_at(list_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("input signature list is not a metadata tuple".into()))?;
    let mut kept = Vec::with_capacity(list_items.len());
    for item in list_items {
        let mut is_bary = false;
        if let Some(r) = md_ref(&item) {
            let body = m.md_at(r)?;
            let tuple = md_items(body)?
                .ok_or_else(|| DxilError::InvalidIr(format!("signature element !{r} is not a tuple")))?;
            if let Some(name) = element_name(&tuple) {
                is_bary = name.eq_ignore_ascii_case("SV_Barycentrics");
            }
        }
        if !is_bary {
            kept.push(item);
        }
    }

    // Validate entry point property metadata and locate the i64 flags field.
    let props_ref = md_ref(&ei.eitems[4]).ok_or_else(|| {
        DxilError::InvalidIr("shader properties metadata reference missing".into())
    })?;
    let props_body = m.md_at(props_ref)?;
    let mut props = md_items(props_body)?
        .ok_or_else(|| DxilError::InvalidIr("shader properties metadata is not a tuple".into()))?;
    let mut flags_idx: Option<usize> = None;
    let mut i = 0usize;
    while i + 1 < props.len() {
        let prop_ty = parse_int(&props[i])?;
        if prop_ty == 0 {
            if !props[i + 1].trim().starts_with("i64 ") {
                return Err(DxilError::InvalidIr(
                    "shader flags property is not i64".into(),
                ));
            }
            flags_idx = Some(i + 1);
            break;
        }
        i += 2;
    }
    let flags_idx = flags_idx
        .ok_or_else(|| DxilError::InvalidIr("shader flags property (type 0) missing".into()))?;
    let flags = parse_int(&props[flags_idx])?;
    let new_flags = flags & !SHADER_FLAG_BARYCENTRICS;
    props[flags_idx] = format!("i64 {new_flags}");

    let new_list_body = format!("!{{{}}}", kept.join(", "));
    let new_props_body = format!("!{{{}}}", props.join(", "));
    m.set_md(list_ref, &new_list_body)?;
    m.set_md(props_ref, &new_props_body)?;
    Ok(PsBarycentricsSanitize::Sanitized(m.to_text()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::parse_sig_elements;

    fn fixture(extra_body: &str, input_extra: &str, flags: i64) -> String {
        format!(
            "%struct = type {{ i32 }}\n\
define void @main() {{\n\
{extra_body}  ret void\n\
}}\n\
!dx.shaderModel = !{{!3}}\n\
!dx.entryPoints = !{{!5}}\n\
!3 = !{{!\"ps\", i32 6, i32 6}}\n\
!5 = !{{void ()* @main, !\"main\", !6, null, !14}}\n\
!6 = !{{!7, !11, null}}\n\
!7 = !{{!8{input_extra}}}\n\
!8 = !{{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 2, i32 1, i8 4, i32 0, i8 0, !10}}\n\
!9 = !{{i32 0}}\n\
!10 = !{{i32 3, i32 15}}\n\
!11 = !{{!12}}\n\
!12 = !{{i32 0, !\"SV_Target\", i8 9, i8 16, !9, i8 0, i32 1, i8 4, i32 0, i8 0, !10}}\n\
!14 = !{{i32 0, i64 {flags}}}\n"
        )
    }

    const BARY_ELEM: &str = "\n!15 = !{i32 1, !\"SV_Barycentrics\", i8 9, i8 28, !9, i8 2, i32 1, i8 3, i32 -1, i8 -1, null}";

    fn with_bary_unused(flags: i64) -> String {
        let mut ll = fixture("", ", !15", flags);
        ll.push_str(BARY_ELEM);
        ll.push('\n');
        ll
    }

    fn with_bary_used(flags: i64) -> String {
        let mut ll = fixture(
            "  %b = call float @dx.op.loadInput.f32(i32 4, i32 1, i32 0, i8 0, i32 undef)\n",
            ", !15",
            flags,
        );
        ll.push_str(BARY_ELEM);
        ll.push('\n');
        ll
    }

    #[test]
    fn ps_without_barycentrics_is_not_barycentric() {
        let ll = fixture("", "", 0);
        assert_eq!(
            sanitize_ps_barycentrics_ll(&ll).unwrap(),
            PsBarycentricsSanitize::NotBarycentric
        );
    }

    #[test]
    fn unused_barycentrics_is_removed_and_flag_cleared() {
        let flags = SHADER_FLAG_BARYCENTRICS | 0x10;
        let ll = with_bary_unused(flags);
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        assert!(out.contains("!7 = !{!8}"));
        assert!(out.contains("!14 = !{i32 0, i64 16}"));
        assert!(out.contains("SV_Position"));
        assert!(out.contains("SV_Target"));
        let m = IrModule::parse(&out);
        let ei = entry_info_of(&m).unwrap();
        let elems = parse_sig_elements(&m, md_ref(&ei.sig[0])).unwrap();
        assert_eq!(elems.len(), 1);
        assert_eq!(elems[0].name, "SV_Position");
        // Idempotent.
        assert_eq!(
            sanitize_ps_barycentrics_ll(&out).unwrap(),
            PsBarycentricsSanitize::NotBarycentric
        );
    }

    #[test]
    fn used_barycentrics_load_input_is_used() {
        let ll = with_bary_used(SHADER_FLAG_BARYCENTRICS);
        assert_eq!(
            sanitize_ps_barycentrics_ll(&ll).unwrap(),
            PsBarycentricsSanitize::Used
        );
    }

    #[test]
    fn attribute_at_vertex_is_used() {
        let mut ll = fixture(
            "  %a = call float @dx.op.attributeAtVertex.f32(i32 4, i32 0, i32 0, i8 0, i32 0)\n",
            ", !15",
            SHADER_FLAG_BARYCENTRICS,
        );
        ll.push_str(BARY_ELEM);
        ll.push('\n');
        assert_eq!(
            sanitize_ps_barycentrics_ll(&ll).unwrap(),
            PsBarycentricsSanitize::Used
        );
    }

    #[test]
    fn case_insensitive_and_multiple_barycentric_elements() {
        let mut ll = fixture(
            "",
            ", !15, !16",
            SHADER_FLAG_BARYCENTRICS | 0x8,
        );
        ll.push_str("\n!15 = !{i32 1, !\"sv_barycentrics\", i8 9, i8 28, !9, i8 2, i32 1, i8 3, i32 -1, i8 -1, null}\n");
        ll.push_str("!16 = !{i32 2, !\"SV_BARYCENTRICS\", i8 9, i8 28, !9, i8 2, i32 1, i8 3, i32 -1, i8 -1, null}\n");
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        assert!(out.contains("!7 = !{!8}"));
        assert!(!out.contains("!{!8, !15"));
        assert!(out.contains("!{i32 0, i64 8}"));
    }

    #[test]
    fn malformed_properties_returns_invalid_ir() {
        let ll = with_bary_unused(SHADER_FLAG_BARYCENTRICS).replace(
            "!14 = !{i32 0, i64 ",
            "!14 = !{i32 7, i64 ",
        );
        assert!(matches!(
            sanitize_ps_barycentrics_ll(&ll),
            Err(DxilError::InvalidIr(_))
        ));
        let missing = with_bary_unused(SHADER_FLAG_BARYCENTRICS)
            .replace("null, !14}", "null, null}");
        assert!(matches!(
            sanitize_ps_barycentrics_ll(&missing),
            Err(DxilError::InvalidIr(_))
        ));
    }

    #[test]
    fn dxbc_requires_barycentrics_bit() {
        // Build a minimal DXBC container with only an SFI0 chunk.
        let make = |flags: u64| -> Vec<u8> {
            let c = DxbcContainer {
                hash: [0; 16],
                version: 1,
                parts: vec![crate::dxbc::DxbcPart {
                    fourcc: *b"SFI0",
                    data: flags.to_le_bytes().to_vec(),
                }],
            };
            c.to_bytes().unwrap()
        };
        assert!(!dxbc_requires_barycentrics(&make(0)));
        assert!(!dxbc_requires_barycentrics(&make(0x4_0000)));
        assert!(dxbc_requires_barycentrics(&make(0x2_0000)));
        assert!(dxbc_requires_barycentrics(&make(0x0602_4002)));
        assert!(!dxbc_requires_barycentrics(&make(0x0600_4002)));
        assert!(!dxbc_requires_barycentrics(&[]));
    }
}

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

use std::collections::{BTreeMap, BTreeSet};

use crate::dxbc::{parse_sfi0, DxbcContainer, SFI0_REQUIRES_BARYCENTRICS};
use crate::ir::{
    entry_info_of, is_integer_literal, md_items, md_ref, parse_int, parse_sig_elements, IrModule,
};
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

/// A literal `@dx.op.loadInput.*` input-signature id reference in a line:
/// `(token_start, token_end, id)` byte spans of the decimal id token.
type LoadInputRef = (usize, usize, i64);
/// Rewrites for one line: original line index and its `(start, end, new_id)`s.
type LineEdits = (usize, Vec<LoadInputRef>);

/// Finds the byte range of the top-level `(start, end)` arguments between
/// `open` and its matching `close` parenthesis in `code`.
fn split_call_args(code: &str, open: usize, close: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut depth = 0i32;
    let mut start = open + 1;
    let base = open + 1;
    for (i, ch) in code[base..close].char_indices() {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 0 => {
                ranges.push((start, base + i));
                start = base + i + 1;
            }
            _ => {}
        }
    }
    ranges.push((start, close));
    ranges
}

const INPUT_SIG_OPS: [&str; 4] = [
    "@dx.op.loadInput",
    "@dx.op.evalCentroid",
    "@dx.op.evalSampleIndex",
    "@dx.op.evalSnapped",
];

fn mentions_input_sig_op(code: &str) -> bool {
    INPUT_SIG_OPS.iter().any(|n| code.contains(n))
}

/// Scans every op in `code` that carries an input-signature id as its second
/// call argument (`loadInput`, `evalCentroid`, `evalSampleIndex`,
/// `evalSnapped`) and returns the byte spans and values of the literal id
/// token. `Err(())` means a call form whose id could not be proven to be a
/// literal integer and therefore cannot be rewritten safely.
fn scan_input_sig_refs(code: &str) -> Result<Vec<LoadInputRef>, ()> {
    let mut refs = Vec::new();
    for needle in INPUT_SIG_OPS {
        let mut pos = 0usize;
        while let Some(rel) = code[pos..].find(needle) {
            let at = pos + rel;
            let after = &code[at + needle.len()..];
            let open_rel = after.find('(').ok_or(())?;
            let open = at + needle.len() + open_rel;
            let mut depth = 0i32;
            let mut close = None;
            for (i, ch) in code[open..].char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let close = close.ok_or(())?;
            let args = split_call_args(code, open, close);
            if args.len() < 2 {
                return Err(());
            }
            let (a_start, a_end) = args[1];
            let arg = &code[a_start..a_end];
            let trimmed = arg.trim();
            let leading = arg.len() - arg.trim_start().len();
            let trimmed_start = a_start + leading;
            let rest = trimmed.strip_prefix("i32").ok_or(())?;
            if rest.is_empty() || !rest.starts_with(char::is_whitespace) {
                return Err(());
            }
            let lit = rest.trim_start();
            if lit.is_empty() || !is_integer_literal(lit) {
                return Err(());
            }
            let lit_offset = trimmed.len() - lit.len();
            let tok_start = trimmed_start + lit_offset;
            let tok_end = tok_start + lit.len();
            let id = lit.parse::<i64>().map_err(|_| ())?;
            refs.push((tok_start, tok_end, id));
            pos = close + 1;
        }
    }
    refs.sort_by_key(|r| r.0);
    Ok(refs)
}

/// Returns true when `body` contains a metadata reference token `!id` that is
/// not a prefix/suffix of a longer `!<digits>` id.
fn md_ref_occurs(body: &str, id: i64) -> bool {
    let pat = format!("!{id}");
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find(&pat) {
        let start = pos + rel;
        let end = start + pat.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_digit();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_digit();
        if before_ok && after_ok {
            return true;
        }
        pos = end;
    }
    false
}

/// True when metadata node `node` is referenced by any metadata tuple other
/// than the input signature list `list_ref` (e.g. shared with another
/// signature). In that case the node must not be mutated in place.
fn referenced_outside(m: &IrModule, node: i64, list_ref: i64) -> bool {
    for (&id, body) in &m.md {
        if id == node || id == list_ref {
            continue;
        }
        if md_ref_occurs(body, node) {
            return true;
        }
    }
    false
}

/// Attempts to remove an unused `SV_Barycentrics` input signature element from
/// a pixel shader LLVM 3.7 IR text and clear the barycentrics shader flag.
///
/// Removing elements reindexes the remaining input signature element ids
/// (`0..new_len`) and rewrites every literal input-signature id argument of
/// `@dx.op.loadInput.*` and `@dx.op.eval*` ops through the same
/// `old_id -> new_id` mapping.
///
/// Returns:
/// - [`PsBarycentricsSanitize::NotBarycentric`] when no input signature
///   element is named `SV_Barycentrics` (case-insensitive),
/// - [`PsBarycentricsSanitize::Used`] when any such element id is read by a
///   `@dx.op.loadInput.*` / `@dx.op.eval*` call, when any such call has a
///   non-literal/unknown/unparseable id argument, or when the module
///   references `@dx.op.attributeAtVertex`,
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

    // Validate signature list metadata and build the old -> new id mapping
    // before modifying anything.
    let list_ref = input_list_ref
        .ok_or_else(|| DxilError::InvalidIr("input signature list reference missing".into()))?;
    let list_items = md_items(m.md_at(list_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("input signature list is not a metadata tuple".into()))?;
    struct ElemPlan {
        old_ref: i64,
        new_body: Option<String>,
    }
    let mut plan: Vec<ElemPlan> = Vec::with_capacity(list_items.len());
    let mut seen_ids: BTreeSet<i64> = BTreeSet::new();
    let mut old_to_new: BTreeMap<i64, i64> = BTreeMap::new();
    let mut next_id = 0i64;
    for item in list_items {
        let old_ref = md_ref(&item).ok_or_else(|| {
            DxilError::InvalidIr(format!("signature element is not a metadata ref: {item}"))
        })?;
        let body = m.md_at(old_ref)?;
        let mut tuple = md_items(body)?.ok_or_else(|| {
            DxilError::InvalidIr(format!("signature element !{old_ref} is not a tuple"))
        })?;
        if tuple.is_empty() {
            return Err(DxilError::InvalidIr(format!(
                "signature element !{old_ref} is empty"
            )));
        }
        let old_id = parse_int(&tuple[0])?;
        if !seen_ids.insert(old_id) {
            return Err(DxilError::InvalidIr(format!(
                "duplicate input signature id {old_id}"
            )));
        }
        let name = element_name(&tuple).ok_or_else(|| {
            DxilError::InvalidIr(format!(
                "signature element !{old_ref} has no semantic name"
            ))
        })?;
        if name.eq_ignore_ascii_case("SV_Barycentrics") {
            continue;
        }
        let new_id = next_id;
        next_id += 1;
        old_to_new.insert(old_id, new_id);
        let new_body = if new_id != old_id {
            tuple[0] = format!("i32 {new_id}");
            Some(format!("!{{{}}}", tuple.join(", ")))
        } else {
            None
        };
        plan.push(ElemPlan {
            old_ref,
            new_body,
        });
    }

    // Usage scan: any loadInput of a barycentrics id, any non-literal/unknown
    // loadInput id, or any attributeAtVertex (which may sample barycentrics
    // implicitly) blocks sanitization. Collect literal id token rewrites.
    let mut line_edits: Vec<LineEdits> = Vec::new();
    for (li, raw) in m.lines.iter().enumerate() {
        let code = raw.split(';').next().unwrap_or(raw);
        if code.contains("@dx.op.attributeAtVertex") {
            return Ok(PsBarycentricsSanitize::Used);
        }
        if !mentions_input_sig_op(code) {
            continue;
        }
        let trimmed_code = code.trim_start();
        if trimmed_code.starts_with("declare ") || trimmed_code.starts_with("declare\t") {
            continue;
        }
        let refs = match scan_input_sig_refs(code) {
            Ok(refs) => refs,
            Err(()) => return Ok(PsBarycentricsSanitize::Used),
        };
        if refs.is_empty() {
            // The needle was present but no rewriteable call was found; treat
            // conservatively.
            return Ok(PsBarycentricsSanitize::Used);
        }
        let mut edits = Vec::new();
        for (start, end, id) in refs {
            if bary_ids.contains(&id) {
                return Ok(PsBarycentricsSanitize::Used);
            }
            let Some(&new_id) = old_to_new.get(&id) else {
                // Reference to an id not present in the input signature.
                return Ok(PsBarycentricsSanitize::Used);
            };
            if new_id != id {
                edits.push((start, end, new_id));
            }
        }
        if !edits.is_empty() {
            line_edits.push((li, edits));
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

    // All validation passed; now mutate the module.
    for (li, mut edits) in line_edits {
        edits.sort_by_key(|a| std::cmp::Reverse(a.0));
        let line = &mut m.lines[li];
        for (start, end, new_id) in edits {
            line.replace_range(start..end, &new_id.to_string());
        }
    }
    let changed_refs: Vec<i64> = plan
        .iter()
        .filter_map(|e| e.new_body.as_ref().map(|_| e.old_ref))
        .collect();
    let shared: BTreeSet<i64> = changed_refs
        .into_iter()
        .filter(|&r| referenced_outside(&m, r, list_ref))
        .collect();
    let mut kept_refs: Vec<String> = Vec::with_capacity(plan.len());
    for e in plan {
        let final_ref = match e.new_body {
            Some(body) if shared.contains(&e.old_ref) => {
                // Copy metadata instead of mutating a node shared with another
                // signature (e.g. output signature).
                let new_ref = m.add_md(&body);
                format!("!{new_ref}")
            }
            Some(body) => {
                m.set_md(e.old_ref, &body)?;
                format!("!{}", e.old_ref)
            }
            None => format!("!{}", e.old_ref),
        };
        kept_refs.push(final_ref);
    }
    let new_list_body = format!("!{{{}}}", kept_refs.join(", "));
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

    fn multi_sig_fixture(elems: &[(i64, &str)], body: &str, flags: i64) -> String {
        let refs: Vec<String> = (0..elems.len()).map(|i| format!("!{}", 20 + i)).collect();
        let mut out = format!(
            "%struct = type {{ i32 }}\n\
define void @main() {{\n\
{body}  ret void\n\
}}\n\
!dx.shaderModel = !{{!3}}\n\
!dx.entryPoints = !{{!5}}\n\
!3 = !{{!\"ps\", i32 6, i32 6}}\n\
!5 = !{{void ()* @main, !\"main\", !6, null, !14}}\n\
!6 = !{{!7, !11, null}}\n\
!7 = !{{{}}}\n\
!9 = !{{i32 0}}\n\
!10 = !{{i32 3, i32 15}}\n\
!11 = !{{!12}}\n\
!12 = !{{i32 0, !\"SV_Target\", i8 9, i8 16, !9, i8 0, i32 1, i8 4, i32 0, i8 0, !10}}\n\
!14 = !{{i32 0, i64 {flags}}}\n",
            refs.join(", ")
        );
        for (i, (id, name)) in elems.iter().enumerate() {
            out.push_str(&format!(
                "!{} = !{{i32 {}, !\"{}\", i8 9, i8 0, !9, i8 2, i32 1, i8 2, i32 {}, i8 0, !10}}\n",
                20 + i,
                id,
                name,
                i
            ));
        }
        out
    }

    #[test]
    fn barycentrics_in_middle_reindexes_ids_and_load_inputs() {
        let elems = [
            (0, "SV_Position"),
            (1, "SV_Barycentrics"),
            (2, "TEXCOORD"),
            (3, "COLOR"),
        ];
        let body = "  %a = call float @dx.op.loadInput.f32(i32 4, i32 0, i32 0, i8 0, i32 undef)\n\
  %b = call float @dx.op.loadInput.f32(i32 4, i32 2, i32 0, i8 0, i32 undef)\n\
  %c = call float @dx.op.loadInput.f32(i32 4, i32 3, i32 0, i8 1, i32 undef)\n";
        let ll = multi_sig_fixture(&elems, body, SHADER_FLAG_BARYCENTRICS | 0x10);
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        assert!(out.contains("!7 = !{!20, !22, !23}"), "{out}");
        assert!(!out.contains("!7 = !{!20, !21"));
        assert!(out.contains("!22 = !{i32 1, !\"TEXCOORD\""));
        assert!(out.contains("!23 = !{i32 2, !\"COLOR\""));
        assert!(out.contains("call float @dx.op.loadInput.f32(i32 4, i32 0,"));
        assert!(out.contains("call float @dx.op.loadInput.f32(i32 4, i32 1,"));
        assert!(out.contains("call float @dx.op.loadInput.f32(i32 4, i32 2,"));
        assert!(!out.contains("i32 4, i32 3,"));
        assert!(out.contains("!14 = !{i32 0, i64 16}"));
        let m = IrModule::parse(&out);
        let ei = entry_info_of(&m).unwrap();
        let parsed = parse_sig_elements(&m, md_ref(&ei.sig[0])).unwrap();
        let ids: Vec<i64> = parsed.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![0, 1, 2]);
        let names: Vec<&str> = parsed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["SV_Position", "TEXCOORD", "COLOR"]);
    }

    #[test]
    fn multiple_middle_barycentrics_reindex_remaining_elements() {
        let elems = [
            (0, "SV_Position"),
            (1, "SV_Barycentrics"),
            (2, "SV_Barycentrics"),
            (3, "TEXCOORD"),
            (4, "COLOR"),
        ];
        let body = "  %a = call float @dx.op.loadInput.f32(i32 4, i32 3, i32 0, i8 0, i32 undef)\n\
  %b = call float @dx.op.loadInput.f32(i32 4, i32 4, i32 0, i8 1, i32 undef)\n";
        let ll = multi_sig_fixture(&elems, body, SHADER_FLAG_BARYCENTRICS);
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        assert!(out.contains("!7 = !{!20, !23, !24}"), "{out}");
        assert!(out.contains("!23 = !{i32 1, !\"TEXCOORD\""));
        assert!(out.contains("!24 = !{i32 2, !\"COLOR\""));
        assert!(out.contains("call float @dx.op.loadInput.f32(i32 4, i32 1,"));
        assert!(out.contains("call float @dx.op.loadInput.f32(i32 4, i32 2,"));
        assert!(out.contains("!14 = !{i32 0, i64 0}"));
    }

    #[test]
    fn eval_ops_reference_input_ids_are_rewritten_or_used() {
        let elems = [
            (0, "SV_Position"),
            (1, "SV_Barycentrics"),
            (2, "TEXCOORD"),
            (3, "COLOR"),
        ];
        let body = "  %a = call float @dx.op.evalCentroid.f32(i32 89, i32 3, i32 0, i8 2)\n\
  %b = call float @dx.op.evalSampleIndex.f32(i32 88, i32 2, i32 0, i8 1, i32 0)\n\
  %c = call float @dx.op.evalSnapped.f32(i32 87, i32 3, i32 0, i8 0, i32 1, i32 1)\n";
        let ll = multi_sig_fixture(&elems, body, SHADER_FLAG_BARYCENTRICS);
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        assert!(out.contains("@dx.op.evalCentroid.f32(i32 89, i32 2,"));
        assert!(out.contains("@dx.op.evalSampleIndex.f32(i32 88, i32 1,"));
        assert!(out.contains("@dx.op.evalSnapped.f32(i32 87, i32 2,"));
        assert!(!out.contains("i32 89, i32 3,"));
        assert!(!out.contains("i32 88, i32 2,"));
        assert!(!out.contains("i32 87, i32 3,"));

        // Evaluating barycentrics directly is a real use: do not sanitize.
        let bary_eval = multi_sig_fixture(
            &elems,
            "  %a = call float @dx.op.evalCentroid.f32(i32 89, i32 1, i32 0, i8 0)\n",
            SHADER_FLAG_BARYCENTRICS,
        );
        assert_eq!(
            sanitize_ps_barycentrics_ll(&bary_eval).unwrap(),
            PsBarycentricsSanitize::Used
        );
        let dyn_eval = multi_sig_fixture(
            &elems,
            "  %a = call float @dx.op.evalCentroid.f32(i32 89, i32 %id, i32 0, i8 0)\n",
            SHADER_FLAG_BARYCENTRICS,
        );
        assert_eq!(
            sanitize_ps_barycentrics_ll(&dyn_eval).unwrap(),
            PsBarycentricsSanitize::Used
        );
    }

    #[test]
    fn unknown_or_non_literal_load_input_id_is_used() {
        let elems = [(0, "SV_Position"), (1, "SV_Barycentrics"), (2, "TEXCOORD")];
        let unknown = multi_sig_fixture(
            &elems,
            "  %a = call float @dx.op.loadInput.f32(i32 4, i32 9, i32 0, i8 0, i32 undef)\n",
            SHADER_FLAG_BARYCENTRICS,
        );
        assert_eq!(
            sanitize_ps_barycentrics_ll(&unknown).unwrap(),
            PsBarycentricsSanitize::Used
        );
        let non_literal = multi_sig_fixture(
            &elems,
            "  %a = call float @dx.op.loadInput.f32(i32 4, i32 %idx, i32 0, i8 0, i32 undef)\n",
            SHADER_FLAG_BARYCENTRICS,
        );
        assert_eq!(
            sanitize_ps_barycentrics_ll(&non_literal).unwrap(),
            PsBarycentricsSanitize::Used
        );
        let malformed = multi_sig_fixture(
            &elems,
            "  %a = call float @dx.op.loadInput.f32(i32 4)\n",
            SHADER_FLAG_BARYCENTRICS,
        );
        assert_eq!(
            sanitize_ps_barycentrics_ll(&malformed).unwrap(),
            PsBarycentricsSanitize::Used
        );
    }

    #[test]
    fn shared_element_metadata_is_copied_not_mutated() {
        // The element with old id 2 is also referenced by the output signature
        // (here a second list !30) and must not be mutated in place.
        let elems = [(0, "SV_Position"), (1, "SV_Barycentrics"), (2, "TEXCOORD")];
        let mut ll = multi_sig_fixture(&elems, "", SHADER_FLAG_BARYCENTRICS);
        ll.push_str("!30 = !{!22}\n");
        let PsBarycentricsSanitize::Sanitized(out) =
            sanitize_ps_barycentrics_ll(&ll).unwrap()
        else {
            panic!("expected Sanitized");
        };
        // Original !22 (old id 2) remains untouched for !30, while input list
        // points at a fresh reindexed metadata node.
        assert!(out.contains("!22 = !{i32 2, !\"TEXCOORD\""));
        assert!(out.contains("!30 = !{!22}"));
        assert!(out.contains("!20 = !{i32 0"));
        assert!(out.contains("!7 = !{!20, !31}"), "{out}");
        assert!(out.contains("!31 = !{i32 1, !\"TEXCOORD\""));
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

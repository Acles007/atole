//! Tier-0 direct Pull-VS lowering (Hito 5B): Mesh Shader (`ms_6_5+`) ->
//! Vertex Shader (`vs_6_5+`) without compute, scratch buffers, or barriers.
//!
//! The generated vertex shader is invoked as
//! `DrawInstanced(max_prims * 3, total_groups, 0, 0)`:
//! - `SV_VertexID = prim * 3 + corner` (`prim = vid / 3`, `corner = vid % 3`)
//! - `SV_InstanceID = local group index inside the chunk`
//!
//! Group coordinates are reconstructed from root constants at `space999, b0`
//! (`{ox, oy, oz, nx, ny, nz}`). The MS entry body is cloned twice: Pass A
//! (with `tid = prim`) extracts output counts and triangle indices, and Pass B
//! (with `tid = vertex index`) computes vertex attributes for the corner's
//! vertex. Invalid invocations emit `SV_Position = NaN` (or zero for other
//! outputs) so the rasterizer discards them.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::convert_ms::{
    parse_emit_indices, parse_set_mesh_counts, parse_store_vo, parse_vs_tid,
};
use crate::ir::{
    add_group_bounds, call_post_dominates, disassemble_dxbc_to_ll, drop_unused_decls, ensure_decl,
    ensure_type, entry_fn_name, entry_info_of, is_integer_literal, label_of, lower_native16,
    md_items, md_ref, parse_int, parse_sig_elements, shader_kind_of, IrModule, SigElem,
};
use crate::DxilError;

/// Result of the Tier-0 pull-VS eligibility analysis.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullVsEligibility {
    pub eligible: bool,
    pub blocker: Option<String>,
    pub max_verts: i64,
    pub max_prims: i64,
    pub nthreads: i64,
}

/// Result of lowering an MS entry point to a Tier-0 direct pull-VS.
#[derive(Clone, Debug)]
pub struct PullVsConvertResult {
    pub ll: String,
    pub max_verts: i64,
    pub max_prims: i64,
    pub nthreads: i64,
    pub nan_sanitized: bool,
}

fn ineligible(
    mut e: PullVsEligibility,
    msg: impl Into<String>,
) -> Result<PullVsEligibility, DxilError> {
    e.eligible = false;
    e.blocker = Some(msg.into());
    Ok(e)
}

fn parse_entry_props(
    m: &IrModule,
    ei: &crate::ir::EntryInfo,
) -> Result<(i64, Vec<String>, Vec<String>), DxilError> {
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let mut flags = 0i64;
    let mut other = Vec::new();
    let mut ms_state: Vec<String> = Vec::new();
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            let st = md_items(m.md_at(r)?)?
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state tuple".into()))?;
            ms_state = st;
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        } else {
            other.push(props[i].clone());
            other.push(props[i + 1].clone());
        }
        i += 2;
    }
    Ok((flags, other, ms_state))
}

fn parse_ms_state(
    m: &IrModule,
    st: &[String],
) -> Result<(Vec<i64>, i64, i64, i64), DxilError> {
    if st.len() < 4 {
        return Err(DxilError::InvalidIr(
            "mesh shader state incomplete".into(),
        ));
    }
    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads tuple".into()))?;
    let mut dims = Vec::with_capacity(3);
    for x in dims_raw {
        dims.push(parse_int(&x)?);
    }
    while dims.len() < 3 {
        dims.push(1);
    }
    let max_verts = parse_int(&st[1])?;
    let max_prims = parse_int(&st[2])?;
    let topology_raw = parse_int(&st[3])?;
    Ok((dims, max_verts, max_prims, topology_raw))
}

fn entry_body_range(
    m: &IrModule,
    fn_name: &str,
) -> Result<(usize, usize), DxilError> {
    let define = format!("define void @{fn_name}()");
    let start = m
        .lines
        .iter()
        .position(|ln| ln.starts_with(&define))
        .ok_or_else(|| DxilError::InvalidIr("entry function definition not found".into()))?;
    let end = m.lines[start..]
        .iter()
        .position(|ln| ln.starts_with('}'))
        .map(|r| start + r)
        .ok_or_else(|| DxilError::InvalidIr("entry function end not found".into()))?;
    Ok((start, end))
}

/// Analyzes whether an MS LLVM 3.7 IR text can be lowered to Tier-0 direct
/// Pull-VS. Malformed IR returns `Err`; well-formed but unsupported shaders
/// return `Ok(PullVsEligibility { eligible: false, blocker: Some(..), .. })`.
pub fn analyze_pull_vs_eligibility(ms_ll_raw: &str) -> Result<PullVsEligibility, DxilError> {
    let ms_ll = lower_native16(ms_ll_raw)?;
    analyze_pull_vs_eligibility_clean(&ms_ll)
}

fn analyze_pull_vs_eligibility_clean(ms_ll: &str) -> Result<PullVsEligibility, DxilError> {
    let m = IrModule::parse(ms_ll);
    let sk = shader_kind_of(&m)?;
    if sk.kind != "ms" {
        return ineligible(
            PullVsEligibility::default(),
            format!("not a mesh shader ({})", sk.kind),
        );
    }
    if sk.major < 6 || (sk.major == 6 && sk.minor < 5) {
        return ineligible(
            PullVsEligibility::default(),
            "mesh shader below SM 6.5",
        );
    }
    let ei = entry_info_of(&m)?;
    let (_flags, _other, st) = parse_entry_props(&m, &ei)?;
    let (dims, max_verts, max_prims, topology_raw) = parse_ms_state(&m, &st)?;
    let nthreads = dims[0]
        .saturating_mul(dims[1])
        .saturating_mul(dims[2]);
    let base = PullVsEligibility {
        eligible: false,
        blocker: None,
        max_verts,
        max_prims,
        nthreads,
    };

    if dims[1] != 1 || dims[2] != 1 {
        let s = dims
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return ineligible(base, format!("numthreads [{s}]"));
    }
    if nthreads <= 0 {
        return ineligible(base, "invalid numthreads");
    }
    if max_verts <= 0 || max_prims <= 0 {
        return ineligible(base, "invalid mesh output limits");
    }
    if max_verts > nthreads || max_prims > nthreads {
        return ineligible(base, "max_verts/max_prims exceed numthreads");
    }
    if topology_raw != 2 {
        return ineligible(base, "non-triangle output topology");
    }
    if ei.sig.len() > 2 && ei.sig[2] != "null" {
        return ineligible(base, "per-primitive outputs");
    }
    let outputs = parse_sig_elements(&m, md_ref(&ei.sig[1]))?;
    let has_position = outputs
        .iter()
        .any(|e| e.name.eq_ignore_ascii_case("SV_POSITION"));
    if !has_position {
        return ineligible(base, "SV_Position output missing");
    }
    if ms_ll.contains("addrspace(3)") {
        return ineligible(base, "groupshared memory");
    }
    if ms_ll.contains("@dx.op.barrier") || ms_ll.contains("@dx.op.wave") || ms_ll.contains("@dx.op.quad")
    {
        return ineligible(base, "barrier or wave/quad op");
    }
    if ms_ll.contains("@dx.op.bufferStore")
        || ms_ll.contains("@dx.op.rawBufferStore")
        || ms_ll.contains("@dx.op.textureStore")
        || ms_ll.contains("@dx.op.atomic")
        || ms_ll.contains("@dx.op.bufferUpdateCounter")
    {
        return ineligible(base, "UAV writes");
    }
    if ms_ll.contains("@dx.op.getMeshPayload") {
        return ineligible(base, "payload");
    }
    if ms_ll.contains("@dx.op.storePrimitiveOutput") {
        return ineligible(base, "storePrimitiveOutput");
    }

    let fn_name = entry_fn_name(&ei.eitems[0])?;
    let (start, end) = entry_body_range(&m, &fn_name)?;
    let body = &m.lines[start + 1..end];

    let ret_count = body
        .iter()
        .filter(|ln| {
            ln.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .starts_with("ret")
        })
        .count();
    if ret_count != 1 {
        return ineligible(base, "multiple or missing ret");
    }

    let mut tid_ssas: HashSet<String> = HashSet::new();
    let mut set_counts = 0usize;
    let mut emit_count = 0usize;
    let mut emit_p: Option<String> = None;
    let mut vo_vis: Vec<String> = Vec::new();
    let mut vo_count = 0usize;
    for raw_ln in body {
        let code = raw_ln.split(';').next().unwrap_or(raw_ln).trim();
        if code.is_empty() {
            continue;
        }
        if let Some((lhs, op, c)) = parse_vs_tid(code) {
            if matches!(op, "threadIdInGroup" | "flattenedThreadIdInGroup" | "threadId")
                && c == 0
            {
                tid_ssas.insert(lhs);
            }
            continue;
        }
        if code.contains("@dx.op.setMeshOutputCounts") {
            if parse_set_mesh_counts(code).is_none() {
                return Err(DxilError::Unsupported(format!(
                    "unhandled mesh op form: {code}"
                )));
            }
            set_counts += 1;
        } else if code.contains("@dx.op.emitIndices") {
            let Some((p, _v0, _v1, _v2)) = parse_emit_indices(code) else {
                return Err(DxilError::Unsupported(format!(
                    "unhandled mesh op form: {code}"
                )));
            };
            emit_count += 1;
            emit_p = Some(p);
        } else if code.contains("@dx.op.storeVertexOutput") {
            let Some(sv) = parse_store_vo(code) else {
                return Err(DxilError::Unsupported(format!(
                    "unhandled mesh op form: {code}"
                )));
            };
            if !is_integer_literal(&sv.row) {
                return ineligible(base.clone(), "dynamic vertex output row");
            }
            if !matches!(sv.ty.as_str(), "f32" | "i32" | "f16" | "i16") {
                return ineligible(
                    base.clone(),
                    format!("unsupported storeVertexOutput type {}", sv.ty),
                );
            }
            vo_count += 1;
            vo_vis.push(sv.vi);
        }
        if code.contains("@dx.op.threadIdInGroup")
            || code.contains("@dx.op.flattenedThreadIdInGroup")
            || code.contains("@dx.op.groupId.i32")
            || code.contains("@dx.op.threadId.i32")
        {
            return Err(DxilError::Unsupported(format!(
                "unhandled mesh op form: {code}"
            )));
        }
    }

    // The counts call must be unique and executed unconditionally on every
    // path (post-dominate entry). In DXC IR for packed-instancing shaders the
    // call lives in the merge block after the instance-count branch, which is
    // still post-dominated; that is accepted here.
    if set_counts != 1
        || !call_post_dominates(body, "@dx.op.setMeshOutputCounts(")
    {
        return ineligible(
            base,
            "setMeshOutputCounts must appear once and post-dominate entry",
        );
    }
    if emit_count != 1 {
        return ineligible(base, "emitIndices must appear once");
    }
    let Some(p) = emit_p else {
        return ineligible(base, "emitIndices must appear once");
    };
    if !tid_ssas.contains(&p) {
        return ineligible(base, "emitIndices not indexed by thread id");
    }
    if vo_count == 0 {
        return ineligible(base, "no vertex outputs written");
    }
    if vo_vis.iter().any(|v| *v != p) {
        return ineligible(base, "vertex outputs not indexed by the thread id");
    }

    Ok(PullVsEligibility {
        eligible: true,
        blocker: None,
        max_verts,
        max_prims,
        nthreads,
    })
}

/// Convenience wrapper: decodes DXBC/DXIL in pure Rust and runs
/// [`analyze_pull_vs_eligibility`].
pub fn analyze_pull_vs_eligibility_from_dxbc(
    ms_dxbc: &[u8],
) -> Result<PullVsEligibility, DxilError> {
    let ll = disassemble_dxbc_to_ll(ms_dxbc)?;
    analyze_pull_vs_eligibility(&ll)
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SlotKey {
    sig_id: i64,
    row: i64,
    col: i64,
    ty: String,
}

fn ll_ty_of(ty: &str) -> Result<&'static str, DxilError> {
    match ty {
        "f32" => Ok("float"),
        "i32" => Ok("i32"),
        "f16" => Ok("half"),
        "i16" => Ok("i16"),
        other => Err(DxilError::Unsupported(format!(
            "storeVertexOutput.{other} unsupported"
        ))),
    }
}

fn zero_lit(llty: &str) -> &'static str {
    match llty {
        "float" | "half" => "0.000000e+00",
        _ => "0",
    }
}

fn collect_type_names(lines: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for ln in lines {
        if ln.starts_with('%') {
            if let Some(pos) = ln.find(" = type ") {
                let name = ln[..pos].trim();
                if !name.is_empty() {
                    set.insert(name.to_string());
                }
            }
        }
    }
    set
}

fn is_local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$' | b'-')
}

fn rename_locals(line: &str, prefix: &str, type_names: &HashSet<String>) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            // Copy quoted strings verbatim.
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let ch = line[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
                if ch == '"' {
                    break;
                }
                if ch == '\\' && i < bytes.len() {
                    let ch2 = line[i..].chars().next().unwrap_or('\0');
                    out.push(ch2);
                    i += ch2.len_utf8();
                }
            }
            continue;
        }
        if c == b'%' {
            let start = i;
            if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != b'"' {
                    j += 1;
                }
                if j < bytes.len() {
                    j += 1;
                }
                out.push_str(&line[start..j]);
                i = j;
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len() && is_local_char(bytes[j]) {
                j += 1;
            }
            if j == i + 1 {
                out.push('%');
                i += 1;
                continue;
            }
            let tok = &line[start..j];
            if type_names.contains(tok) {
                out.push_str(tok);
            } else {
                out.push('%');
                out.push_str(prefix);
                out.push('.');
                out.push_str(&tok[1..]);
            }
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ---------------------------------------------------------------------------
// Static slice + CFG pruning for each cloned pass
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PhiEntry {
    value: String,
    block: String,
}

#[derive(Clone, Debug)]
struct PassInstr {
    raw: String,
    def: Option<String>,
    uses: Vec<String>,
    phi_header: Option<String>,
    phi_entries: Option<Vec<PhiEntry>>,
    is_root: bool,
}

#[derive(Clone, Debug)]
enum PassTerm {
    BrUncond {
        target: String,
    },
    BrCond {
        cond: String,
        t: String,
        f: String,
    },
    Raw {
        raw: String,
        uses: Vec<String>,
        targets: Vec<String>,
    },
}

impl PassTerm {
    fn targets(&self) -> Vec<String> {
        match self {
            PassTerm::BrUncond { target } => vec![target.clone()],
            PassTerm::BrCond { t, f, .. } => vec![t.clone(), f.clone()],
            PassTerm::Raw { targets, .. } => targets.clone(),
        }
    }

    fn first_target(&self) -> Option<&str> {
        match self {
            PassTerm::BrUncond { target } => Some(target.as_str()),
            PassTerm::BrCond { t, .. } => Some(t.as_str()),
            PassTerm::Raw { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
struct PassBlock {
    label: String,
    instrs: Vec<PassInstr>,
    term: PassTerm,
}

fn is_local_token(tok: &str, marker: &str) -> bool {
    let t = tok.trim();
    if !t.starts_with(marker) || t.len() <= marker.len() {
        return false;
    }
    t[marker.len()..].bytes().all(is_local_char)
}

fn preceded_by_label(line: &str, pos: usize) -> bool {
    let pre = &line[..pos];
    pre.trim_end_matches([' ', '\t']).ends_with("label")
}

fn scan_local_tokens(
    line: &str,
    marker: &str,
    skip_label_targets: bool,
) -> Vec<(usize, usize, String)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_quote = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_quote {
            if c == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_quote = true;
            i += 1;
            continue;
        }
        if c == b'%' {
            let start = i;
            if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != b'"' {
                    j += 1;
                }
                if j < bytes.len() {
                    j += 1;
                }
                i = j;
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len() && is_local_char(bytes[j]) {
                j += 1;
            }
            if j == i + 1 {
                i += 1;
                continue;
            }
            let tok = &line[start..j];
            if tok.starts_with(marker)
                && !(skip_label_targets && preceded_by_label(line, start))
            {
                out.push((start, j, tok.to_string()));
            }
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    out
}

fn lines_use_emu_token(lines: &[String], token: &str) -> bool {
    lines.iter().any(|line| {
        scan_local_tokens(line, "%emu.", false)
            .into_iter()
            .any(|(_, _, tok)| tok == token)
    })
}

fn replace_locals(
    line: &str,
    subst: &BTreeMap<String, String>,
    marker: &str,
    skip_label_targets: bool,
) -> String {
    if subst.is_empty() {
        return line.to_string();
    }
    let tokens = scan_local_tokens(line, marker, skip_label_targets);
    if tokens.is_empty() {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut last = 0usize;
    for (start, end, tok) in tokens {
        out.push_str(&line[last..start]);
        match subst.get(&tok) {
            Some(v) => out.push_str(v),
            None => out.push_str(&tok),
        }
        last = end;
    }
    out.push_str(&line[last..]);
    out
}

fn parse_def(line: &str, marker: &str) -> Option<(String, usize)> {
    if !line.starts_with(marker) {
        return None;
    }
    let bytes = line.as_bytes();
    let mut j = 1usize;
    while j < bytes.len() && is_local_char(bytes[j]) {
        j += 1;
    }
    let tok = line[..j].to_string();
    let after = &line[j..];
    let trimmed = after.trim_start();
    if !trimmed.starts_with('=') || trimmed.starts_with("==") {
        return None;
    }
    let eq_offset = j + (after.len() - trimmed.len());
    Some((tok, eq_offset))
}

fn instr_has_unknown_call(line: &str) -> bool {
    let Some(pos) = line.find("call ") else {
        return false;
    };
    let rest = &line[pos + 5..];
    let Some(at) = rest.find('@') else {
        return true;
    };
    let after = &rest[at + 1..];
    let end = after
        .bytes()
        .position(|b| !is_local_char(b))
        .unwrap_or(after.len());
    let name = &after[..end];
    !name.starts_with("dx.op.")
}

fn scan_label_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("label %") {
        let start = pos + rel + 7;
        let rest = &text[start..];
        let end = rest
            .bytes()
            .position(|b| !is_local_char(b))
            .unwrap_or(rest.len());
        if end > 0 {
            out.push(rest[..end].to_string());
        }
        pos = start + end;
    }
    out
}

fn is_terminator_line(t: &str) -> bool {
    t.starts_with("unreachable")
        || t.starts_with("br ")
        || t.starts_with("switch ")
        || t.starts_with("indirectbr ")
        || t.starts_with("ret ")
        || t == "ret"
}

fn parse_terminator(line: &str, marker: &str) -> Result<PassTerm, DxilError> {
    let t = line.trim();
    if let Some(body) = t.strip_prefix("br ") {
        let body = body.trim();
        if let Some(rest) = body.strip_prefix("label ") {
            let target = rest
                .trim()
                .strip_prefix('%')
                .ok_or_else(|| DxilError::Unsupported(format!("unhandled branch form: {t}")))?;
            let target = target
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            if target.is_empty() {
                return Err(DxilError::Unsupported(format!(
                    "unhandled branch form: {t}"
                )));
            }
            return Ok(PassTerm::BrUncond { target });
        }
        if let Some(rest) = body.strip_prefix("i1 ") {
            let parts: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
            if parts.len() == 3 && parts[1].starts_with("label ") && parts[2].starts_with("label ")
            {
                let cond = parts[0].trim().to_string();
                let t1 = parts[1][6..].trim().strip_prefix('%').ok_or_else(|| {
                    DxilError::Unsupported(format!("unhandled branch form: {t}"))
                })?;
                let t2 = parts[2][6..].trim().strip_prefix('%').ok_or_else(|| {
                    DxilError::Unsupported(format!("unhandled branch form: {t}"))
                })?;
                return Ok(PassTerm::BrCond {
                    cond,
                    t: t1.to_string(),
                    f: t2.to_string(),
                });
            }
        }
        return Err(DxilError::Unsupported(format!(
            "unhandled branch form: {t}"
        )));
    }
    if t.starts_with("switch ") || t.starts_with("indirectbr ") {
        let targets = scan_label_targets(t);
        let uses = scan_local_tokens(t, marker, true)
            .into_iter()
            .map(|x| x.2)
            .collect();
        return Ok(PassTerm::Raw {
            raw: t.to_string(),
            uses,
            targets,
        });
    }
    if t.starts_with("unreachable") {
        return Ok(PassTerm::Raw {
            raw: t.to_string(),
            uses: Vec::new(),
            targets: Vec::new(),
        });
    }
    if t.starts_with("ret") {
        return Err(DxilError::Unsupported(format!(
            "unconverted ret in pass body: {t}"
        )));
    }
    Err(DxilError::Unsupported(format!(
        "unsupported terminator in pass body: {t}"
    )))
}

fn parse_phi(
    line: &str,
    marker: &str,
) -> Result<Option<(String, Vec<PhiEntry>)>, DxilError> {
    let Some(pos) = line.find(" = phi ") else {
        return Ok(None);
    };
    let Some(bracket) = line.find('[') else {
        return Ok(None);
    };
    if bracket < pos {
        return Ok(None);
    }
    let header = line[..bracket].trim_end().to_string();
    let bytes = line.as_bytes();
    let mut entries = Vec::new();
    let mut i = bracket;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let start = i + 1;
            let mut depth = 1usize;
            let mut j = start;
            while j < bytes.len() {
                if bytes[j] == b'[' {
                    depth += 1;
                } else if bytes[j] == b']' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            if j >= bytes.len() {
                return Err(DxilError::InvalidIr(format!("malformed phi: {line}")));
            }
            let inner = &line[start..j];
            let Some(comma) = inner.rfind(',') else {
                return Err(DxilError::InvalidIr(format!("malformed phi entry: {line}")));
            };
            let value = inner[..comma].trim().to_string();
            if value.is_empty() {
                return Err(DxilError::InvalidIr(format!("malformed phi value: {line}")));
            }
            let block_raw = inner[comma + 1..].trim();
            let block = block_raw
                .strip_prefix('%')
                .ok_or_else(|| DxilError::InvalidIr(format!("malformed phi block: {line}")))?
                .to_string();
            if block.is_empty() {
                return Err(DxilError::InvalidIr(format!("malformed phi block: {line}")));
            }
            entries.push(PhiEntry { value, block });
            i = j + 1;
        } else {
            i += 1;
        }
    }
    if entries.is_empty() {
        return Err(DxilError::InvalidIr(format!("phi without entries: {line}")));
    }
    let _ = marker;
    Ok(Some((header, entries)))
}

fn pass_label_of(t: &str, label_prefix: &str) -> Option<String> {
    let name = t.strip_suffix(':')?;
    if name.starts_with(label_prefix)
        && name.len() > label_prefix.len()
        && !name.chars().any(|c| c.is_whitespace())
    {
        Some(name.to_string())
    } else {
        None
    }
}

fn parse_pass_body(
    lines: &[String],
    prefix: &str,
    exit_label: &str,
) -> Result<Vec<PassBlock>, DxilError> {
    let marker = format!("%{prefix}.");
    let label_prefix = format!("{prefix}.");
    let mut blocks: Vec<PassBlock> = Vec::new();
    let mut cur_label: Option<String> = None;
    let mut cur_instrs: Vec<PassInstr> = Vec::new();
    let mut cur_term: Option<PassTerm> = None;

    for raw in lines {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(lbl) = pass_label_of(t, &label_prefix) {
            if let Some(prev) = cur_label.take() {
                let term = cur_term.take().ok_or_else(|| {
                    DxilError::InvalidIr(format!("pass block {prev} missing terminator"))
                })?;
                blocks.push(PassBlock {
                    label: prev,
                    instrs: std::mem::take(&mut cur_instrs),
                    term,
                });
            } else if !cur_instrs.is_empty() {
                return Err(DxilError::InvalidIr(
                    "instruction before first pass label".into(),
                ));
            }
            if blocks.iter().any(|b| b.label == lbl) {
                return Err(DxilError::InvalidIr(format!(
                    "duplicate pass label {lbl}"
                )));
            }
            cur_label = Some(lbl);
            cur_term = None;
            continue;
        }
        let Some(lbl) = cur_label.as_deref() else {
            return Err(DxilError::InvalidIr(
                "instruction before first pass label".into(),
            ));
        };
        if cur_term.is_some() {
            return Err(DxilError::InvalidIr(format!(
                "instruction after terminator in {lbl}"
            )));
        }
        if is_terminator_line(t) {
            cur_term = Some(parse_terminator(t, &marker)?);
            continue;
        }
        let def_info = parse_def(t, &marker);
        let def = def_info.as_ref().map(|(tok, _)| tok.clone());
        let is_root = match &def {
            None => true,
            Some(_) => instr_has_unknown_call(t),
        };
        let (phi_header, phi_entries) = match parse_phi(t, &marker)? {
            Some((h, e)) => (Some(h), Some(e)),
            None => (None, None),
        };
        let uses = if phi_entries.is_some() {
            Vec::new()
        } else if let Some((_, eq)) = def_info {
            scan_local_tokens(&t[eq + 1..], &marker, false)
                .into_iter()
                .map(|x| x.2)
                .collect()
        } else {
            scan_local_tokens(t, &marker, false)
                .into_iter()
                .map(|x| x.2)
                .collect()
        };
        cur_instrs.push(PassInstr {
            raw: t.to_string(),
            def,
            uses,
            phi_header,
            phi_entries,
            is_root,
        });
    }
    if let Some(prev) = cur_label.take() {
        let term = cur_term.take().ok_or_else(|| {
            DxilError::InvalidIr(format!("pass block {prev} missing terminator"))
        })?;
        blocks.push(PassBlock {
            label: prev,
            instrs: cur_instrs,
            term,
        });
    }
    if blocks.is_empty() {
        return Err(DxilError::InvalidIr("empty pass body".into()));
    }
    let labels: HashSet<&str> = blocks.iter().map(|b| b.label.as_str()).collect();
    for b in &blocks {
        for tgt in b.term.targets() {
            if tgt != exit_label && !labels.contains(tgt.as_str()) {
                return Err(DxilError::InvalidIr(format!(
                    "pass branch target without label: {tgt}"
                )));
            }
        }
    }
    Ok(blocks)
}

struct CfgCtx<'a> {
    blocks: &'a [PassBlock],
    index: &'a BTreeMap<String, usize>,
    exit_label: &'a str,
    keep: &'a [bool],
    bypass: &'a [bool],
}

impl CfgCtx<'_> {
    fn resolve(&self, target: &str) -> String {
        let mut cur = target.to_string();
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        loop {
            if cur == self.exit_label {
                return cur;
            }
            let Some(&bi) = self.index.get(&cur) else {
                return self.exit_label.to_string();
            };
            if self.bypass.get(bi).copied().unwrap_or(false) {
                if !seen.insert(bi) {
                    return self.exit_label.to_string();
                }
                let Some(next) = self.blocks[bi].term.first_target() else {
                    return self.exit_label.to_string();
                };
                cur = next.to_string();
                continue;
            }
            if self.keep.get(bi).copied().unwrap_or(false) {
                return cur;
            }
            return self.exit_label.to_string();
        }
    }
}

fn compute_live_closure(
    cfg: &CfgCtx<'_>,
    def_map: &BTreeMap<String, (usize, usize)>,
    marker: &str,
    value_roots: &[String],
) -> Vec<Vec<bool>> {
    let blocks = cfg.blocks;
    let index = cfg.index;
    let keep = cfg.keep;
    let mut live: Vec<Vec<bool>> = blocks
        .iter()
        .map(|b| vec![false; b.instrs.len()])
        .collect();
    let mut instr_work: Vec<(usize, usize)> = Vec::new();
    let mut value_work: Vec<String> = Vec::new();

    for root in value_roots {
        let t = root.trim();
        if is_local_token(t, marker) {
            value_work.push(t.to_string());
        }
    }
    for (bi, b) in blocks.iter().enumerate() {
        for (ii, ins) in b.instrs.iter().enumerate() {
            if ins.is_root {
                instr_work.push((bi, ii));
            }
        }
        if keep.get(bi).copied().unwrap_or(false) {
            match &b.term {
                PassTerm::BrCond { cond, t, f } => {
                    let e1 = cfg.resolve(t);
                    let e2 = cfg.resolve(f);
                    if e1 != e2 && is_local_token(cond, marker) {
                        value_work.push(cond.trim().to_string());
                    }
                }
                PassTerm::Raw { uses, .. } => {
                    for u in uses {
                        value_work.push(u.clone());
                    }
                }
                PassTerm::BrUncond { .. } => {}
            }
        }
    }

    loop {
        while let Some((bi, ii)) = instr_work.pop() {
            if live[bi][ii] {
                continue;
            }
            live[bi][ii] = true;
            let ins = &blocks[bi].instrs[ii];
            if let Some(entries) = &ins.phi_entries {
                for e in entries {
                    if is_local_token(&e.value, marker) {
                        if let Some(&pbi) = index.get(&e.block) {
                            if keep.get(pbi).copied().unwrap_or(false) {
                                value_work.push(e.value.trim().to_string());
                            }
                        }
                    }
                }
            } else {
                for u in &ins.uses {
                    value_work.push(u.clone());
                }
            }
        }
        let Some(val) = value_work.pop() else {
            break;
        };
        if let Some(&(bi, ii)) = def_map.get(&val) {
            if !live[bi][ii] {
                instr_work.push((bi, ii));
            }
        }
    }
    live
}

fn filter_phi_entries(
    entries: &[PhiEntry],
    keep: &[bool],
    index: &BTreeMap<String, usize>,
) -> Vec<PhiEntry> {
    entries
        .iter()
        .filter(|e| {
            index
                .get(&e.block)
                .map(|&bi| keep.get(bi).copied().unwrap_or(false))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

fn block_has_live_phi(bi: usize, blocks: &[PassBlock], live: &[Vec<bool>]) -> bool {
    blocks[bi]
        .instrs
        .iter()
        .enumerate()
        .any(|(ii, ins)| ins.phi_entries.is_some() && live[bi][ii])
}

fn remap_label_targets(text: &str, cfg: &CfgCtx<'_>) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0usize;
    while i < bytes.len() {
        let is_label_kw = text[i..].starts_with("label")
            && (i == 0 || !is_local_char(bytes[i - 1]))
            && (i + 5 >= bytes.len()
                || bytes[i + 5] == b' '
                || bytes[i + 5] == b'\t');
        if is_label_kw {
            out.push_str("label");
            i += 5;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                out.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'%' {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && is_local_char(bytes[j]) {
                    j += 1;
                }
                let lbl = &text[start..j];
                let eff = cfg.resolve(lbl);
                out.push('%');
                out.push_str(&eff);
                i = j;
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn emit_terminator(
    term: &PassTerm,
    cfg: &CfgCtx<'_>,
    marker: &str,
    subst: &BTreeMap<String, String>,
) -> String {
    match term {
        PassTerm::BrUncond { target } => {
            let eff = cfg.resolve(target);
            format!("br label %{eff}")
        }
        PassTerm::BrCond { cond, t, f } => {
            let e1 = cfg.resolve(t);
            let e2 = cfg.resolve(f);
            if e1 == e2 {
                format!("br label %{e1}")
            } else {
                let c = replace_locals(cond.trim(), subst, marker, false);
                format!("br i1 {c}, label %{e1}, label %{e2}")
            }
        }
        PassTerm::Raw { raw, .. } => {
            let remapped = remap_label_targets(raw, cfg);
            replace_locals(&remapped, subst, marker, true)
        }
    }
}

fn resolve_phi_candidate(
    key: &str,
    candidates: &BTreeMap<String, String>,
) -> Option<String> {
    let mut cur = key.to_string();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    loop {
        if !seen.insert(cur.clone()) {
            return None;
        }
        let next = candidates.get(&cur)?;
        let trimmed = next.trim();
        if candidates.contains_key(trimmed) {
            cur = trimmed.to_string();
        } else {
            return Some(trimmed.to_string());
        }
    }
}

fn prune_pass_body(
    lines: Vec<String>,
    prefix: &str,
    pass_a: bool,
    value_roots: &[String],
) -> Result<(Vec<String>, Vec<String>), DxilError> {
    let exit_label = if pass_a { "emu.pass_b" } else { "emu.done" };
    let marker = format!("%{prefix}.");
    let blocks = parse_pass_body(&lines, prefix, exit_label)?;
    let n = blocks.len();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for (bi, b) in blocks.iter().enumerate() {
        if index.insert(b.label.clone(), bi).is_some() {
            return Err(DxilError::InvalidIr(format!(
                "duplicate pass label {}",
                b.label
            )));
        }
    }
    let entry_label = format!("{prefix}.0");
    let entry = blocks
        .iter()
        .position(|b| b.label == entry_label)
        .ok_or_else(|| {
            DxilError::InvalidIr(format!("missing entry label {entry_label} in pass body"))
        })?;
    let mut def_map: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (bi, b) in blocks.iter().enumerate() {
        for (ii, ins) in b.instrs.iter().enumerate() {
            if let Some(def) = &ins.def {
                if def_map.insert(def.clone(), (bi, ii)).is_some() {
                    return Err(DxilError::InvalidIr(format!(
                        "duplicate SSA definition in pass body: {def}"
                    )));
                }
            }
        }
    }

    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(n);
    for b in &blocks {
        let mut list = Vec::new();
        for tgt in b.term.targets() {
            if let Some(&si) = index.get(&tgt) {
                if !list.contains(&si) {
                    list.push(si);
                }
            }
        }
        succs.push(list);
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (bi, list) in succs.iter().enumerate() {
        for &si in list {
            if !preds[si].contains(&bi) {
                preds[si].push(bi);
            }
        }
    }
    let mut reachable = vec![false; n];
    let mut stack = vec![entry];
    reachable[entry] = true;
    while let Some(bi) = stack.pop() {
        for &si in &succs[bi] {
            if !reachable[si] {
                reachable[si] = true;
                stack.push(si);
            }
        }
    }

    let mut bypass = vec![false; n];
    let mut live: Vec<Vec<bool>> = Vec::new();
    let mut keep = vec![false; n];
    let max_outer = n + 4;
    let mut done = false;
    for _ in 0..max_outer {
        let mut keep_inner = vec![false; n];
        keep_inner[entry] = true;
        let mut inner_ok = false;
        let max_inner = n + 4;
        for _ in 0..max_inner {
            let cfg = CfgCtx {
                blocks: &blocks,
                index: &index,
                exit_label,
                keep: &keep_inner,
                bypass: &bypass,
            };
            let new_live = compute_live_closure(&cfg, &def_map, &marker, value_roots);
            let mut can = vec![false; n];
            let mut stack = Vec::new();
            for (bi, lv) in new_live.iter().enumerate() {
                if lv.iter().any(|&x| x) {
                    can[bi] = true;
                    stack.push(bi);
                }
            }
            while let Some(bi) = stack.pop() {
                for &p in &preds[bi] {
                    if !can[p] {
                        can[p] = true;
                        stack.push(p);
                    }
                }
            }
            let mut new_keep = vec![false; n];
            for (bi, k) in new_keep.iter_mut().enumerate() {
                *k = reachable[bi] && can[bi] && !bypass[bi];
            }
            new_keep[entry] = true;
            let same = new_keep == keep_inner;
            live = new_live;
            keep_inner = new_keep;
            if same {
                inner_ok = true;
                break;
            }
        }
        if !inner_ok {
            return Err(DxilError::InvalidIr(
                "pull-VS CFG pruning liveness did not converge".into(),
            ));
        }
        keep = keep_inner;

        let mut new_bypass = bypass.clone();
        let mut changed = false;
        let cfg = CfgCtx {
            blocks: &blocks,
            index: &index,
            exit_label,
            keep: &keep,
            bypass: &bypass,
        };
        for bi in 0..n {
            if bi == entry || bypass[bi] || !keep[bi] {
                continue;
            }
            if live[bi].iter().any(|&x| x) {
                continue;
            }
            let can_bypass = match &blocks[bi].term {
                PassTerm::BrUncond { .. } => true,
                PassTerm::BrCond { t, f, .. } => cfg.resolve(t) == cfg.resolve(f),
                PassTerm::Raw { .. } => false,
            };
            if !can_bypass {
                continue;
            }
            let mut ok = true;
            for tgt in blocks[bi].term.targets() {
                if let Some(&ui) = index.get(&tgt) {
                    if block_has_live_phi(ui, &blocks, &live) {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let Some(first) = blocks[bi].term.first_target() else {
                continue;
            };
            let mut cur = first.to_string();
            let mut seen: BTreeSet<usize> = BTreeSet::new();
            let mut cycle = false;
            loop {
                if cur == exit_label {
                    break;
                }
                let Some(&ci) = index.get(&cur) else {
                    break;
                };
                if ci == bi {
                    cycle = true;
                    break;
                }
                if !bypass[ci] {
                    break;
                }
                if !seen.insert(ci) {
                    cycle = true;
                    break;
                }
                let Some(next) = blocks[ci].term.first_target() else {
                    cycle = true;
                    break;
                };
                cur = next.to_string();
            }
            if !cycle {
                new_bypass[bi] = true;
                changed = true;
            }
        }
        if !changed {
            done = true;
            break;
        }
        bypass = new_bypass;
    }
    if !done {
        return Err(DxilError::InvalidIr(
            "pull-VS CFG pruning did not converge".into(),
        ));
    }

    // Filter live phis and build substitution map for single-entry phis.
    let mut candidates: BTreeMap<String, String> = BTreeMap::new();
    for (bi, b) in blocks.iter().enumerate() {
        if !keep[bi] {
            continue;
        }
        for (ii, ins) in b.instrs.iter().enumerate() {
            if !live[bi][ii] {
                continue;
            }
            if let Some(entries) = &ins.phi_entries {
                let kept_entries = filter_phi_entries(entries, &keep, &index);
                if kept_entries.len() <= 1 {
                    let Some(def) = &ins.def else {
                        return Err(DxilError::InvalidIr(format!(
                            "phi without definition: {}",
                            ins.raw
                        )));
                    };
                    let val = kept_entries
                        .first()
                        .map(|e| e.value.trim().to_string())
                        .unwrap_or_else(|| "undef".to_string());
                    candidates.insert(def.clone(), val);
                }
            }
        }
    }
    let mut subst: BTreeMap<String, String> = BTreeMap::new();
    for key in candidates.keys() {
        if let Some(val) =
            resolve_phi_candidate(key, &candidates).filter(|v| v.as_str() != key.as_str())
        {
            subst.insert(key.clone(), val);
        }
    }
    let resolved_roots: Vec<String> = value_roots
        .iter()
        .map(|root| {
            let t = root.trim();
            subst.get(t).cloned().unwrap_or_else(|| t.to_string())
        })
        .collect();

    let substitute_value = |value: &str| -> String {
        let t = value.trim();
        subst.get(t).cloned().unwrap_or_else(|| t.to_string())
    };

    let mut out = Vec::new();
    for (bi, b) in blocks.iter().enumerate() {
        if !keep[bi] {
            continue;
        }
        out.push(format!("{}:", b.label));
        for (ii, ins) in b.instrs.iter().enumerate() {
            if !live[bi][ii] {
                continue;
            }
            if let Some(entries) = &ins.phi_entries {
                let def = ins.def.as_ref().ok_or_else(|| {
                    DxilError::InvalidIr(format!("phi without definition: {}", ins.raw))
                })?;
                if subst.contains_key(def) {
                    continue;
                }
                let header = ins.phi_header.as_ref().ok_or_else(|| {
                    DxilError::InvalidIr(format!("malformed phi: {}", ins.raw))
                })?;
                let kept_entries = filter_phi_entries(entries, &keep, &index);
                if kept_entries.is_empty() {
                    return Err(DxilError::InvalidIr(format!(
                        "phi has no live predecessors: {}",
                        ins.raw
                    )));
                }
                let mut parts = Vec::with_capacity(kept_entries.len());
                for e in &kept_entries {
                    let val = substitute_value(&e.value);
                    parts.push(format!("[{}, %{}]", val, e.block));
                }
                out.push(format!("  {} {}", header, parts.join(", ")));
                continue;
            }
            let rewritten = replace_locals(&ins.raw, &subst, &marker, false);
            out.push(format!("  {}", rewritten.trim()));
        }
        let cfg = CfgCtx {
            blocks: &blocks,
            index: &index,
            exit_label,
            keep: &keep,
            bypass: &bypass,
        };
        let term_line = emit_terminator(&b.term, &cfg, &marker, &subst);
        out.push(format!("  {}", term_line.trim()));
    }
    Ok((out, resolved_roots))
}

struct BuiltPass {
    lines: Vec<String>,
    value_roots: Vec<String>,
    vt_site: Option<(String, String)>,
    nan_sanitized: bool,
}

fn fresh_pass_local(
    marker: &str,
    counter: &mut u32,
    used: &mut HashSet<String>,
) -> String {
    loop {
        *counter += 1;
        let cand = format!("{marker}t0s{counter}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
}

fn build_pass_body(
    body_src: &[String],
    prefix: &str,
    tid_reg: &str,
    pass_a: bool,
    sanitize_nan: bool,
    type_names: &HashSet<String>,
    slots: &BTreeSet<SlotKey>,
) -> Result<BuiltPass, DxilError> {
    let marker = format!("%{prefix}.");
    let mut used: HashSet<String> = HashSet::new();
    for raw_ln in body_src {
        let trimmed = raw_ln.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(lbl) = label_of(raw_ln) {
            let name = lbl.strip_prefix('%').unwrap_or(&lbl);
            if name != "0" {
                used.insert(format!("%{prefix}.{name}"));
            }
            continue;
        }
        let code_raw = raw_ln.split(';').next().unwrap_or(raw_ln).trim();
        if code_raw.is_empty() {
            continue;
        }
        let code = rename_locals(code_raw, prefix, type_names);
        for (_, _, tok) in scan_local_tokens(&code, &marker, false) {
            used.insert(tok);
        }
    }
    let mut out = Vec::new();
    out.push(format!("{prefix}.0:"));
    let mut current_label = format!("{prefix}.0");
    let mut counter = 0u32;
    let mut counts_roots: Vec<String> = Vec::new();
    let mut vt_site: Option<(String, String)> = None;
    for raw_ln in body_src {
        let trimmed = raw_ln.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(lbl) = label_of(raw_ln) {
            let name = lbl.strip_prefix('%').unwrap_or(&lbl);
            if name == "0" {
                continue;
            }
            current_label = format!("{prefix}.{name}");
            out.push(format!("{prefix}.{name}:"));
            continue;
        }
        let code_raw = raw_ln.split(';').next().unwrap_or(raw_ln).trim();
        if code_raw.is_empty() {
            continue;
        }
        let code = rename_locals(code_raw, prefix, type_names);
        if let Some((lhs, op, comp)) = parse_vs_tid(&code) {
            let src = match op {
                "threadIdInGroup" | "flattenedThreadIdInGroup" | "threadId" => {
                    if comp == 0 {
                        tid_reg.to_string()
                    } else {
                        "0".to_string()
                    }
                }
                "groupId" => match comp {
                    0 => "%emu.gx".to_string(),
                    1 => "%emu.gy".to_string(),
                    _ => "%emu.gz".to_string(),
                },
                other => {
                    return Err(DxilError::Unsupported(format!(
                        "unsupported thread/group op {other}"
                    )))
                }
            };
            out.push(format!("  {lhs} = add i32 {src}, 0"));
            continue;
        }
        if let Some((v, p)) = parse_set_mesh_counts(&code) {
            if pass_a {
                counts_roots.push(v);
                counts_roots.push(p);
            }
            continue;
        }
        if let Some((_p, v0, v1, v2)) = parse_emit_indices(&code) {
            if pass_a {
                let c1 = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {c1} = icmp eq i32 %emu.corner, 1"));
                let vt01 = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {vt01} = select i1 {c1}, i32 {v1}, i32 {v2}"));
                let c0 = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {c0} = icmp eq i32 %emu.corner, 0"));
                let vsel = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {vsel} = select i1 {c0}, i32 {v0}, i32 {vt01}"));
                vt_site = Some((current_label.clone(), vsel));
            }
            continue;
        }
        if let Some(sv) = parse_store_vo(&code) {
            if pass_a {
                continue;
            }
            let row = sv
                .row
                .trim()
                .parse::<i64>()
                .map_err(|_| DxilError::InvalidIr("dynamic vertex output row".into()))?;
            let key = SlotKey {
                sig_id: sv.sig_id,
                row,
                col: sv.col,
                ty: sv.ty.clone(),
            };
            if !slots.contains(&key) {
                return Err(DxilError::InvalidIr(format!(
                    "missing vertex output slot for storeVertexOutput ({},{},{})",
                    sv.sig_id, row, sv.col
                )));
            }
            let llty = ll_ty_of(&sv.ty)?;
            let mut val = sv.val.clone();
            if sanitize_nan && sv.ty == "f32" {
                let b = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {b} = bitcast float {val} to i32"));
                let a = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {a} = and i32 {b}, 2139095040"));
                let c = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!("  {c} = icmp eq i32 {a}, 2139095040"));
                let s = fresh_pass_local(&marker, &mut counter, &mut used);
                out.push(format!(
                    "  {s} = select i1 {c}, float 0.000000e+00, float {val}"
                ));
                val = s;
            }
            out.push(format!(
                "  call void @dx.op.storeOutput.{}(i32 5, i32 {}, i32 {}, i8 {}, {llty} {val})",
                sv.ty, sv.sig_id, row, sv.col
            ));
            continue;
        }
        if code.contains("@dx.op.getMeshPayload")
            || code.contains("@dx.op.storePrimitiveOutput")
            || code.contains("@dx.op.setMeshOutputCounts")
            || code.contains("@dx.op.emitIndices")
            || code.contains("@dx.op.storeVertexOutput")
            || code.contains("@dx.op.threadIdInGroup")
            || code.contains("@dx.op.flattenedThreadIdInGroup")
            || code.contains("@dx.op.groupId")
            || code.contains("@dx.op.threadId")
        {
            return Err(DxilError::Unsupported(format!(
                "unhandled mesh op form: {}",
                code.trim()
            )));
        }
        let t = code.trim();
        if t.starts_with("ret") {
            if t != "ret void" {
                return Err(DxilError::Unsupported(format!(
                    "unsupported entry ret: {t}"
                )));
            }
            let target = if pass_a { "%emu.pass_b" } else { "%emu.done" };
            out.push(format!("  br label {target}"));
            continue;
        }
        out.push(format!("  {code}"));
    }
    let mut prune_roots = counts_roots.clone();
    if let Some((_, vsel)) = &vt_site {
        prune_roots.push(vsel.clone());
    }
    let (lines, resolved_roots) = prune_pass_body(out, prefix, pass_a, &prune_roots)?;
    let (resolved_counts, resolved_extra) = resolved_roots.split_at(counts_roots.len());
    let resolved_vt = vt_site.map(|(block, _)| {
        let val = resolved_extra
            .first()
            .cloned()
            .unwrap_or_else(|| "0".to_string());
        (block, val)
    });
    let nan_sanitized = sanitize_nan
        && lines
            .iter()
            .any(|l| l.contains(" = and i32 ") && l.contains("2139095040"));
    Ok(BuiltPass {
        lines,
        value_roots: resolved_counts.to_vec(),
        vt_site: resolved_vt,
        nan_sanitized,
    })
}

/// Lowers an MS LLVM 3.7 IR text to a Tier-0 direct pull-VS.
pub fn convert_ms_to_pull_vs(
    ms_ll_raw: &str,
    sanitize_nan: bool,
) -> Result<PullVsConvertResult, DxilError> {
    let ms_ll = lower_native16(ms_ll_raw)?;
    let eligibility = analyze_pull_vs_eligibility_clean(&ms_ll)?;
    if !eligibility.eligible {
        return Err(DxilError::Unsupported(format!(
            "pull-VS ineligible: {}",
            eligibility
                .blocker
                .unwrap_or_else(|| "unknown blocker".to_string())
        )));
    }
    let max_verts = eligibility.max_verts;
    let max_prims = eligibility.max_prims;
    let nthreads = eligibility.nthreads;

    let mut m = IrModule::parse(&ms_ll);
    let sk = shader_kind_of(&m)?;
    let legacy_handles = sk.major < 6 || (sk.major == 6 && sk.minor < 6);
    let mut ei = entry_info_of(&m)?;
    let (flags, other_props, st) = parse_entry_props(&m, &ei)?;
    let _ = parse_ms_state(&m, &st)?;
    let outputs = parse_sig_elements(&m, md_ref(&ei.sig[1]))?;
    let out_by_id: BTreeMap<i64, &SigElem> = outputs.iter().map(|e| (e.id, e)).collect();

    let fn_name = entry_fn_name(&ei.eitems[0])?;
    let (orig_start, orig_end) = entry_body_range(&m, &fn_name)?;
    let body_src: Vec<String> = m.lines[orig_start + 1..orig_end].to_vec();

    // Static vertex-output slots discovered from storeVertexOutput calls.
    let mut slots: BTreeSet<SlotKey> = BTreeSet::new();
    let mut store_tys: BTreeSet<String> = BTreeSet::new();
    for raw_ln in &body_src {
        let code = raw_ln.split(';').next().unwrap_or(raw_ln).trim();
        if code.contains("@dx.op.storeVertexOutput") {
            let sv = parse_store_vo(code).ok_or_else(|| {
                DxilError::Unsupported(format!("unhandled mesh op form: {code}"))
            })?;
            let row = sv
                .row
                .trim()
                .parse::<i64>()
                .map_err(|_| DxilError::InvalidIr("dynamic vertex output row".into()))?;
            let _ = ll_ty_of(&sv.ty)?;
            let _ = is_integer_literal(&sv.row);
            store_tys.insert(sv.ty.clone());
            slots.insert(SlotKey {
                sig_id: sv.sig_id,
                row,
                col: sv.col,
                ty: sv.ty,
            });
        }
    }

    // --- Metadata -> vs_6_x ---
    let sm_name = m
        .named_md("dx.shaderModel")
        .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel metadata not found".into()))?;
    let sm_id = md_ref(&sm_name)
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.shaderModel reference".into()))?;
    m.set_md(
        sm_id,
        &format!("!{{!\"vs\", i32 {}, i32 {}}}", sk.major, sk.minor),
    )?;

    let mask_id = m.add_md("!{i32 3, i32 1}");
    let semidx_id = m.add_md("!{i32 0}");
    let vid_id = m.add_md(&format!(
        "!{{i32 0, !\"SV_VertexID\", i8 5, i8 1, !{semidx_id}, i8 0, i32 1, i8 1, i32 0, i8 0, !{mask_id}}}"
    ));
    let iid_id = m.add_md(&format!(
        "!{{i32 1, !\"SV_InstanceID\", i8 5, i8 2, !{semidx_id}, i8 0, i32 1, i8 1, i32 1, i8 0, !{mask_id}}}"
    ));
    let inputs_id = m.add_md(&format!("!{{!{vid_id}, !{iid_id}}}"));
    let sig_id = m.add_md(&format!("!{{!{inputs_id}, {}, null}}", ei.sig[1]));

    ensure_type(&mut m, "%dx.types.ResRet.i32", "{ i32, i32, i32, i32, i32 }");
    ensure_type(&mut m, "%dx.types.Handle", "{ i8* }");
    ensure_type(&mut m, "%dx.types.ResBind", "{ i32, i32, i32, i8 }");
    ensure_type(&mut m, "%dx.types.ResourceProperties", "{ i32, i32 }");
    ensure_type(&mut m, "%dx.types.CBufRet.i32", "{ i32, i32, i32, i32 }");

    let res_ref = if let Some(r) = md_ref(&ei.eitems[3]) {
        r
    } else {
        let r = m.add_md("!{null, null, null, null}");
        m.lines.push(format!("!dx.resources = !{{!{r}}}"));
        r
    };
    let mut res = m.items_of(&format!("!{res_ref}"))?;
    while res.len() < 4 {
        res.push("null".into());
    }
    let gb = add_group_bounds(&mut m, &mut res, legacy_handles)?;
    m.set_md(res_ref, &format!("!{{{}}}", res.join(", ")))?;

    // Preserve the original MS shader-flags bitmask: unlike MS->CS lowering,
    // pull-VS introduces no raw/structured buffers (0x10), and the validator
    // checks declared flags against actual usage (e.g. ms_game has flags=0).
    let mut new_props = vec!["i32 0".to_string(), format!("i64 {flags}")];
    new_props.extend(other_props);
    let props_id = m.add_md(&format!("!{{{}}}", new_props.join(", ")));
    ei.eitems[2] = format!("!{sig_id}");
    ei.eitems[3] = format!("!{res_ref}");
    ei.eitems[4] = format!("!{props_id}");
    m.set_md(ei.eid, &format!("!{{{}}}", ei.eitems.join(", ")))?;
    m.lines.retain(|ln| !ln.starts_with("!dx.viewIdState"));

    let nounwind = crate::ir::attr_group(&mut m, "nounwind");
    let readnone = crate::ir::attr_group(&mut m, "nounwind readnone");
    ensure_decl(
        &mut m,
        "dx.op.loadInput.i32",
        &format!("declare i32 @dx.op.loadInput.i32(i32, i32, i32, i8, i32) #{readnone}"),
    );
    for ty in &store_tys {
        let llty = ll_ty_of(ty)?;
        ensure_decl(
            &mut m,
            &format!("dx.op.storeOutput.{ty}"),
            &format!(
                "declare void @dx.op.storeOutput.{ty}(i32, i32, i32, i8, {llty}) #{nounwind}"
            ),
        );
    }
    m.lines.retain(|ln| {
        if !ln.starts_with("declare ") {
            return true;
        }
        !(ln.contains("@dx.op.setMeshOutputCounts")
            || ln.contains("@dx.op.emitIndices")
            || ln.contains("@dx.op.storeVertexOutput")
            || ln.contains("@dx.op.storePrimitiveOutput")
            || ln.contains("@dx.op.getMeshPayload")
            || ln.contains("@dx.op.threadIdInGroup.i32")
            || ln.contains("@dx.op.flattenedThreadIdInGroup.i32")
            || ln.contains("@dx.op.groupId.i32")
            || ln.contains("@dx.op.threadId.i32"))
    });

    let type_names = collect_type_names(&m.lines);
    let built_a = build_pass_body(
        &body_src,
        "a",
        "%emu.prim",
        true,
        false,
        &type_names,
        &slots,
    )?;
    // Replace the former %emu.vt alloca store/load with SSA phis in emu.pass_b.
    let mut vt_value = "0".to_string();
    let mut vt_phi_line: Option<String> = None;
    if let Some((emit_block, emit_val)) = &built_a.vt_site {
        let blocks = parse_pass_body(&built_a.lines, "a", "emu.pass_b")?;
        let mut exit_preds: Vec<String> = Vec::new();
        let mut emit_present = false;
        for b in &blocks {
            if b.label == *emit_block {
                emit_present = true;
            }
            if b.term.targets().iter().any(|t| t == "emu.pass_b")
                && !exit_preds.contains(&b.label)
            {
                exit_preds.push(b.label.clone());
            }
        }
        if emit_present && exit_preds.iter().any(|p| p == emit_block) {
            if exit_preds.len() == 1 {
                vt_value = emit_val.clone();
            } else {
                let mut ordered = vec![emit_block.clone()];
                for pred in &exit_preds {
                    if pred != emit_block {
                        ordered.push(pred.clone());
                    }
                }
                let entries: Vec<String> = ordered
                    .iter()
                    .map(|pred| {
                        let val = if pred == emit_block {
                            emit_val.as_str()
                        } else {
                            "0"
                        };
                        format!("[{}, %{}]", val, pred)
                    })
                    .collect();
                vt_phi_line = Some(format!("%emu.vtv = phi i32 {}", entries.join(", ")));
                vt_value = "%emu.vtv".to_string();
            }
        }
    }
    let built_b = build_pass_body(
        &body_src,
        "b",
        &vt_value,
        false,
        sanitize_nan,
        &type_names,
        &slots,
    )?;
    let v_expr = built_a
        .value_roots
        .first()
        .cloned()
        .ok_or_else(|| DxilError::InvalidIr("missing setMeshOutputCounts vertex count".into()))?;
    let p_expr = built_a
        .value_roots
        .get(1)
        .cloned()
        .ok_or_else(|| DxilError::InvalidIr("missing setMeshOutputCounts prim count".into()))?;
    let pass_a_body = built_a.lines;
    let pass_b_body = built_b.lines;
    let nan_sanitized = built_b.nan_sanitized;

    let both_use = |tok: &str| {
        lines_use_emu_token(&pass_a_body, tok) || lines_use_emu_token(&pass_b_body, tok)
    };
    let use_gx = both_use("%emu.gx");
    let use_gy = both_use("%emu.gy");
    let use_gz = both_use("%emu.gz");
    let any_axis = use_gx || use_gy || use_gz;
    let use_inst = any_axis || both_use("%emu.inst");
    let use_corner = both_use("%emu.corner");
    let handle_lines: Vec<String> = gb
        .lines
        .lines()
        .filter(|ln| {
            !ln.trim().is_empty()
                && !ln.contains("%emu.gb0")
                && !ln.contains("%emu.gb1")
                && !ln.contains("extractvalue")
        })
        .map(|ln| ln.to_string())
        .collect();

    // Re-locate the entry function (ensure_type may have inserted lines above).
    let (start, end) = entry_body_range(&m, &fn_name)?;

    let mut fn_lines: Vec<String> = Vec::with_capacity(pass_a_body.len() + pass_b_body.len() + 96);
    fn_lines.push(m.lines[start].clone());
    // %emu.vid and %emu.prim are always needed: validp compares against %emu.prim.
    fn_lines.push("  %emu.vid = call i32 @dx.op.loadInput.i32(i32 4, i32 0, i32 0, i8 0, i32 undef)".into());
    if use_inst {
        fn_lines.push("  %emu.inst = call i32 @dx.op.loadInput.i32(i32 4, i32 1, i32 0, i8 0, i32 undef)".into());
    }
    fn_lines.push("  %emu.prim = udiv i32 %emu.vid, 3".into());
    if use_corner {
        fn_lines.push("  %emu.corner = urem i32 %emu.vid, 3".into());
    }
    if any_axis {
        for line in &handle_lines {
            fn_lines.push(line.clone());
        }
        fn_lines.push("  %emu.gb0 = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 0)".into());
        if use_gx {
            fn_lines.push("  %emu.ox = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 0".into());
        }
        if use_gy {
            fn_lines.push("  %emu.oy = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 1".into());
        }
        if use_gz {
            fn_lines.push("  %emu.oz = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 2".into());
        }
        fn_lines.push("  %emu.dimx = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 3".into());
        if use_gx {
            fn_lines.push("  %emu.lx = urem i32 %emu.inst, %emu.dimx".into());
            fn_lines.push("  %emu.gx = add i32 %emu.lx, %emu.ox".into());
        }
        if use_gy || use_gz {
            fn_lines.push("  %emu.gb1 = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 1)".into());
            fn_lines.push("  %emu.dimy = extractvalue %dx.types.CBufRet.i32 %emu.gb1, 0".into());
            if use_gz {
                fn_lines.push("  %emu.dimz = extractvalue %dx.types.CBufRet.i32 %emu.gb1, 1".into());
            }
            fn_lines.push("  %emu.q = udiv i32 %emu.inst, %emu.dimx".into());
        }
        if use_gy {
            fn_lines.push("  %emu.ly = urem i32 %emu.q, %emu.dimy".into());
            fn_lines.push("  %emu.gy = add i32 %emu.ly, %emu.oy".into());
        }
        if use_gz {
            fn_lines.push("  %emu.lz = udiv i32 %emu.q, %emu.dimy".into());
            fn_lines.push("  %emu.gz = add i32 %emu.lz, %emu.oz".into());
        }
    }
    fn_lines.push("  br label %a.0".into());
    fn_lines.extend(pass_a_body);

    fn_lines.push("emu.pass_b:".into());
    if let Some(phi_line) = &vt_phi_line {
        fn_lines.push(format!("  {phi_line}"));
    }
    fn_lines.push(format!(
        "  %emu.validp = icmp ult i32 %emu.prim, {p_expr}"
    ));
    fn_lines.push(format!(
        "  %emu.validv = icmp ult i32 {vt_value}, {v_expr}"
    ));
    let reuse_validm = v_expr.trim().parse::<i64>().ok() == Some(max_verts);
    if reuse_validm {
        fn_lines.push("  %emu.valid = and i1 %emu.validp, %emu.validv".into());
    } else {
        fn_lines.push(format!(
            "  %emu.validm = icmp ult i32 {vt_value}, {max_verts}"
        ));
        fn_lines.push("  %emu.validpv = and i1 %emu.validp, %emu.validv".into());
        fn_lines.push("  %emu.valid = and i1 %emu.validpv, %emu.validm".into());
    }
    fn_lines.push("  br i1 %emu.valid, label %emu.b_entry, label %emu.invalid".into());
    fn_lines.push("emu.b_entry:".into());
    fn_lines.push("  br label %b.0".into());
    fn_lines.extend(pass_b_body);

    fn_lines.push("emu.done:".into());
    fn_lines.push("  ret void".into());

    fn_lines.push("emu.invalid:".into());
    let need_nan = slots.iter().any(|k| {
        k.ty == "f32"
            && out_by_id
                .get(&k.sig_id)
                .map(|e| e.name.eq_ignore_ascii_case("SV_POSITION"))
                .unwrap_or(false)
    });
    if need_nan {
        fn_lines.push("  %emu.nan = bitcast i32 2143289344 to float".into());
    }
    for key in &slots {
        let llty = ll_ty_of(&key.ty)?;
        let is_pos = out_by_id
            .get(&key.sig_id)
            .map(|e| e.name.eq_ignore_ascii_case("SV_POSITION"))
            .unwrap_or(false);
        let val = if is_pos && key.ty == "f32" {
            "%emu.nan".to_string()
        } else {
            zero_lit(llty).to_string()
        };
        fn_lines.push(format!(
            "  call void @dx.op.storeOutput.{}(i32 5, i32 {}, i32 {}, i8 {}, {llty} {val})",
            key.ty, key.sig_id, key.row, key.col
        ));
    }
    fn_lines.push("  ret void".into());
    fn_lines.push("}".into());

    let mut new_lines = Vec::with_capacity(m.lines.len() + fn_lines.len() + 8);
    for (idx, ln) in m.lines.iter().enumerate() {
        if idx == start {
            new_lines.extend(fn_lines.iter().cloned());
        } else if idx > start && idx <= end {
            continue;
        } else {
            new_lines.push(ln.clone());
        }
    }
    m.lines = drop_unused_decls(new_lines);

    Ok(PullVsConvertResult {
        ll: m.to_text(),
        max_verts,
        max_prims,
        nthreads,
        nan_sanitized,
    })
}

/// Convenience wrapper: decodes DXBC/DXIL in pure Rust, lowers native16, and
/// runs [`convert_ms_to_pull_vs`].
pub fn convert_ms_to_pull_vs_from_dxbc(
    ms_dxbc: &[u8],
    sanitize_nan: bool,
) -> Result<PullVsConvertResult, DxilError> {
    let ll = disassemble_dxbc_to_ll(ms_dxbc)?;
    let lowered = lower_native16(&ll)?;
    convert_ms_to_pull_vs(&lowered, sanitize_nan)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS_PULL_TRI: &str = r#"%struct.Payload = type { [4 x i32], float }
define void @main() {
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 2)
  ret void
}
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)
!dx.shaderModel = !{!3}
!dx.entryPoints = !{!5}
!3 = !{!"ms", i32 6, i32 5}
!5 = !{void ()* @main, !"main", !6, null, !13}
!6 = !{null, !7, null}
!7 = !{!8}
!8 = !{i32 0, !"SV_Position", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}
!9 = !{i32 0}
!10 = !{i32 3, i32 15}
!13 = !{i32 0, i64 0, i32 9, !14}
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}
!15 = !{i32 128, i32 1, i32 1}
"#;

    #[test]
    fn eligibility_accepts_pull_vs_tri_fixture() {
        let e = analyze_pull_vs_eligibility(MS_PULL_TRI).unwrap();
        assert!(e.eligible, "blocker: {:?}", e.blocker);
        assert_eq!(e.blocker, None);
        assert_eq!(e.max_verts, 64);
        assert_eq!(e.max_prims, 126);
        assert_eq!(e.nthreads, 128);
    }

    #[test]
    fn eligibility_rejects_groupshared_payload_missing_position_and_multi_ret() {
        // groupshared
        let gs = MS_PULL_TRI.replace(
            "  ret void",
            "  %g = alloca i32, addrspace(3)\n  ret void",
        );
        let e = analyze_pull_vs_eligibility(&gs).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("groupshared"));

        // payload
        let pl = MS_PULL_TRI.replace(
            "  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)",
            "  %pl = call %struct.Payload* @dx.op.getMeshPayload.struct.Payload(i32 170)\n  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)",
        );
        let e = analyze_pull_vs_eligibility(&pl).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("payload"));

        // missing SV_Position
        let np = MS_PULL_TRI.replace("SV_Position", "POSITION");
        let e = analyze_pull_vs_eligibility(&np).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("SV_Position"));

        // multiple rets
        let mr = MS_PULL_TRI.replace(
            "  ret void",
            "  br i1 true, label %x, label %y\n; <label>:x\n  ret void\n; <label>:y\n  ret void",
        );
        let e = analyze_pull_vs_eligibility(&mr).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("ret"));

        // emitIndices must be indexed by the thread id
        let ei = MS_PULL_TRI.replace("i32 169, i32 %tid", "i32 169, i32 0");
        let e = analyze_pull_vs_eligibility(&ei).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("emitIndices"));

        // Not a mesh shader (e.g. an amplification shader / AS kind).
        let non_ms = MS_PULL_TRI.replace("!\"ms\"", "!\"as\"");
        let e = analyze_pull_vs_eligibility(&non_ms).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("mesh shader"));

        // Barrier/wave/quad ops are rejected.
        let bar = MS_PULL_TRI.replace(
            "  ret void",
            "  call void @dx.op.barrier(i32 80, i32 3)\n  ret void",
        );
        let e = analyze_pull_vs_eligibility(&bar).unwrap();
        assert!(!e.eligible);
        assert!(e.blocker.unwrap().contains("barrier"));
    }

    const MS_PULL_SLICE: &str = r#"%struct.Payload = type { [4 x i32], float }
define void @main() {
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)
  %pcond = icmp ult i32 %tid, 126
  br i1 %pcond, label %emit, label %after_emit
emit:
  %pidx = udiv i32 %tid, 7
  %prem = urem i32 %tid, 7
  %iv0 = add i32 %pidx, %prem
  %iv1 = add i32 %pidx, 1
  %iv2 = add i32 %pidx, 2
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 %iv0, i32 %iv1, i32 %iv2)
  br label %after_emit
after_emit:
  %vcond = icmp ult i32 %tid, 64
  br i1 %vcond, label %vout, label %done
vout:
  %gid = call i32 @dx.op.groupId.i32(i32 94, i32 0)
  %gxid = add i32 %tid, %gid
  %vf = sitofp i32 %gxid to float
  %vmul = fmul fast float %vf, 2.000000e+00
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %vmul, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float %vmul, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float %vmul, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)
  br label %done
done:
  ret void
}
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)
declare i32 @dx.op.groupId.i32(i32, i32)
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)
!dx.shaderModel = !{!3}
!dx.entryPoints = !{!5}
!3 = !{!"ms", i32 6, i32 5}
!5 = !{void ()* @main, !"main", !6, null, !13}
!6 = !{null, !7, null}
!7 = !{!8}
!8 = !{i32 0, !"SV_Position", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}
!9 = !{i32 0}
!10 = !{i32 3, i32 15}
!13 = !{i32 0, i64 0, i32 9, !14}
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}
!15 = !{i32 128, i32 1, i32 1}
"#;

    const MS_PULL_PHI: &str = r#"%struct.Payload = type { [4 x i32], float }
define void @main() {
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)
  %c = icmp eq i32 %tid, 0
  br i1 %c, label %left, label %right
left:
  %la = add i32 %tid, 1
  br label %merge
right:
  %rb = add i32 %tid, 2
  br label %merge
merge:
  %v = phi i32 [ %la, %left ], [ %rb, %right ]
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 %v, i32 %v, i32 %v)
  %cond = icmp ult i32 %v, 64
  br i1 %cond, label %vout, label %done
vout:
  %vf = sitofp i32 %v to float
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %vf, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float %vf, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float %vf, i32 %tid)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)
  br label %done
done:
  ret void
}
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)
!dx.shaderModel = !{!3}
!dx.entryPoints = !{!5}
!3 = !{!"ms", i32 6, i32 5}
!5 = !{void ()* @main, !"main", !6, null, !13}
!6 = !{null, !7, null}
!7 = !{!8}
!8 = !{i32 0, !"SV_Position", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}
!9 = !{i32 0}
!10 = !{i32 3, i32 15}
!13 = !{i32 0, i64 0, i32 9, !14}
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}
!15 = !{i32 128, i32 1, i32 1}
"#;

    fn slice_between<'a>(ll: &'a str, start_line: &str, end_line: &str) -> &'a str {
        let mut offset = 0usize;
        let mut start: Option<usize> = None;
        for line in ll.split_inclusive('\n') {
            let t = line.trim();
            match start {
                None => {
                    if t == start_line {
                        start = Some(offset);
                    }
                }
                Some(s) => {
                    if t == end_line {
                        return &ll[s..offset];
                    }
                }
            }
            offset += line.len();
        }
        panic!("slice delimiters not found: {start_line} .. {end_line}");
    }

    #[test]
    fn slicing_removes_dead_body_per_pass() {
        let e = analyze_pull_vs_eligibility(MS_PULL_SLICE).unwrap();
        assert!(e.eligible, "blocker: {:?}", e.blocker);
        let res = convert_ms_to_pull_vs(MS_PULL_SLICE, false).unwrap();
        let ll = res.ll;
        assert_eq!(ll.matches("emu.pass_b:").count(), 1);
        assert_eq!(ll.matches("emu.done:").count(), 1);
        assert_eq!(ll.matches("emu.invalid:").count(), 1);
        assert!(!ll.contains("emu.final"));
        // No deferred output/count/index allocas or loads.
        assert!(!ll.contains("emu.out"));
        assert!(!ll.contains("%emu.vcnt"));
        assert!(!ll.contains("%emu.pcnt"));
        assert!(!ll.contains("emu.i0"));
        assert!(!ll.contains("emu.i1"));
        assert!(!ll.contains("emu.i2"));
        assert!(!ll.contains("load float"));
        assert!(!ll.contains("select i1 %emu.valid"));
        // vt is SSA: a phi in emu.pass_b, no %emu.vt alloca/load/store.
        assert!(!ll.contains("%emu.vt = alloca"));
        assert!(!ll.contains("i32* %emu.vt"));
        assert!(
            ll.contains("%emu.vtv = phi i32"),
            "expected vt phi in emu.pass_b"
        );
        assert!(ll.contains("%emu.vtv = phi i32 ["));
        // vcnt literal 64 == max_verts: validm reuses validv.
        assert!(!ll.contains("%emu.validm"));
        assert!(!ll.contains("%emu.validpv"));
        assert!(ll.contains("%emu.valid = and i1 %emu.validp, %emu.validv"));
        assert!(ll.contains("br i1 %emu.valid, label %emu.b_entry, label %emu.invalid"));
        // Only group id .x is used: reconstruct gx only, no index-1 CBV load.
        assert!(ll.contains("%emu.inst = call i32 @dx.op.loadInput.i32(i32 4, i32 1"));
        assert!(ll.contains("%emu.gb0 = call"));
        assert!(ll.contains("%emu.ox = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 0"));
        assert!(ll.contains("%emu.dimx = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 3"));
        assert!(ll.contains("%emu.lx = urem i32 %emu.inst, %emu.dimx"));
        assert!(ll.contains("%emu.gx = add i32 %emu.lx, %emu.ox"));
        assert!(!ll.contains("%emu.oy"));
        assert!(!ll.contains("%emu.oz"));
        assert!(!ll.contains("%emu.gb1"));
        assert!(!ll.contains("%emu.dimy"));
        assert!(!ll.contains("%emu.dimz"));
        assert!(!ll.contains("%emu.q ="));
        assert!(!ll.contains("%emu.ly"));
        assert!(!ll.contains("%emu.lz"));
        assert!(!ll.contains("%emu.gy"));
        assert!(!ll.contains("%emu.gz"));
        assert_eq!(
            ll.matches("@dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 0)")
                .count(),
            1
        );

        let pass_a = slice_between(&ll, "a.0:", "emu.pass_b:");
        let pass_b = slice_between(&ll, "b.0:", "emu.done:");
        // Pass A keeps emitIndices index math, its guard and the corner select.
        assert!(pass_a.contains("icmp eq i32 %emu.corner, 1"));
        assert!(pass_a.contains("select i1"));
        assert!(!pass_a.contains("%emu.gx"), "pass A retained dead group id");
        assert!(pass_a.contains("udiv") || pass_a.contains("urem"));
        assert!(pass_a.contains("icmp ult"));
        assert!(pass_a.contains("br i1"));
        assert!(!pass_a.contains("fmul"), "pass A retained vertex math");
        assert!(!pass_a.contains("sitofp"), "pass A retained vertex math");
        assert!(!pass_a.contains("@dx.op.storeVertexOutput"));
        assert!(!pass_a.contains("@dx.op.emitIndices("));
        assert!(!pass_a.contains("storeOutput"));
        // Pass B keeps vertex attributes and writes storeOutput directly.
        assert!(pass_b.contains("fmul"), "pass B lost vertex math");
        assert!(pass_b.contains("%emu.gx"), "pass B lost gid.x use");
        assert!(pass_b.contains("%emu.vtv"), "pass B lost vt phi use");
        assert!(
            pass_b.contains("call void @dx.op.storeOutput.f32"),
            "pass B missing direct storeOutput"
        );
        assert!(!pass_b.contains("%emu.out"));
        assert!(!pass_b.contains("@dx.op.storeVertexOutput"));
        assert!(pass_b.contains("icmp ult"));
        assert!(pass_b.contains("br i1"));
        assert!(!pass_b.contains("udiv"), "pass B retained primitive udiv");
        assert!(!pass_b.contains("urem"), "pass B retained primitive urem");
        assert!(!pass_b.contains("emu.i0"), "pass B retained emu.i0");
        assert!(!pass_b.contains("@dx.op.emitIndices("));

        // Invalid invocations go to a constant storeOutput block with NaN for SV_Position.
        let invalid = slice_between(&ll, "emu.invalid:", "}");
        assert!(invalid.contains("2143289344"));
        assert_eq!(
            invalid.matches("@dx.op.storeOutput.f32").count(),
            4,
            "invalid block must store all slots"
        );
        assert!(invalid.contains("ret void"));
        // Entry labels are referenced from the outer function.
        assert!(ll.contains("br label %a.0"));
        assert!(ll.contains("br label %b.0"));
    }

    #[test]
    fn group_reconstruction_slices_axes() {
        let gy = MS_PULL_SLICE.replace(
            "call i32 @dx.op.groupId.i32(i32 94, i32 0)",
            "call i32 @dx.op.groupId.i32(i32 94, i32 1)",
        );
        let e = analyze_pull_vs_eligibility(&gy).unwrap();
        assert!(e.eligible, "blocker: {:?}", e.blocker);
        let ll_y = convert_ms_to_pull_vs(&gy, false).unwrap().ll;
        assert!(ll_y.contains("%emu.gy = add i32"));
        assert!(ll_y.contains("%emu.gb1 = call"));
        assert!(ll_y.contains("%emu.dimy = extractvalue"));
        assert!(ll_y.contains("%emu.oy = extractvalue"));
        assert!(!ll_y.contains("%emu.dimz"));
        assert!(ll_y.contains("%emu.gb0 = call"));
        assert!(ll_y.contains("%emu.dimx = extractvalue"));
        assert!(ll_y.contains("%emu.q = udiv i32 %emu.inst, %emu.dimx"));
        assert!(!ll_y.contains("%emu.ox"));
        assert!(!ll_y.contains("%emu.oz"));
        assert!(!ll_y.contains("%emu.gx"));
        assert!(!ll_y.contains("%emu.lx"));

        let gz = MS_PULL_SLICE.replace(
            "call i32 @dx.op.groupId.i32(i32 94, i32 0)",
            "call i32 @dx.op.groupId.i32(i32 94, i32 2)",
        );
        let ll_z = convert_ms_to_pull_vs(&gz, false).unwrap().ll;
        assert!(ll_z.contains("%emu.gz = add i32"));
        assert!(ll_z.contains("%emu.lz = udiv i32 %emu.q, %emu.dimy"));
        assert!(ll_z.contains("%emu.oz = extractvalue"));
        assert!(ll_z.contains("%emu.dimz = extractvalue"));
        assert!(!ll_z.contains("%emu.gx"));
        assert!(!ll_z.contains("%emu.gy"));
        assert!(!ll_z.contains("%emu.ox"));
        assert!(!ll_z.contains("%emu.oy"));
    }

    #[test]
    fn pruning_keeps_live_phis_with_both_predecessors() {
        let e = analyze_pull_vs_eligibility(MS_PULL_PHI).unwrap();
        assert!(e.eligible, "blocker: {:?}", e.blocker);
        let ll = convert_ms_to_pull_vs(MS_PULL_PHI, false).unwrap().ll;
        let pass_a = slice_between(&ll, "a.0:", "emu.pass_b:");
        let pass_b = slice_between(&ll, "b.0:", "emu.done:");
        assert!(pass_a.contains("phi i32"), "pass A lost live phi");
        assert!(pass_b.contains("phi i32"), "pass B lost live phi");
        assert!(!pass_a.contains("sitofp"), "pass A retained vertex math");
        assert!(pass_b.contains("sitofp"), "pass B lost vertex math");
        assert!(pass_a.contains("br i1"), "pass A lost branch guard");
        assert!(pass_b.contains("br i1"), "pass B lost branch guard");
        assert!(pass_b.contains("call void @dx.op.storeOutput.f32"));
    }

    #[test]
    fn converts_to_pull_vs_with_two_passes_and_nan_sentinel() {
        let res = convert_ms_to_pull_vs(MS_PULL_TRI, true).unwrap();
        assert!(res.nan_sanitized);
        assert_eq!(res.max_verts, 64);
        assert_eq!(res.max_prims, 126);
        assert_eq!(res.nthreads, 128);
        let ll = res.ll;
        assert!(ll.contains("!\"vs\", i32 6, i32 5"));
        assert!(ll.contains("SV_VertexID"));
        assert!(ll.contains("SV_InstanceID"));
        assert!(ll.contains("loadInput.i32(i32 4, i32 0"));
        // No group id is used: no SV_InstanceID load, handle or CBV load.
        assert!(!ll.contains("loadInput.i32(i32 4, i32 1"));
        assert!(!ll.contains("createHandle"));
        assert!(!ll.contains("cbufferLoadLegacy.i32"));
        assert!(ll.contains("storeOutput.f32"));
        assert!(ll.contains("2143289344"));
        assert!(ll.contains("emu.pass_b"));
        assert!(ll.contains("emu.done:"));
        assert!(ll.contains("emu.invalid:"));
        assert!(ll.contains("%a."));
        assert!(ll.contains("%b."));
        assert!(!ll.contains("@dx.op.setMeshOutputCounts("));
        assert!(!ll.contains("@dx.op.emitIndices("));
        assert!(!ll.contains("@dx.op.storeVertexOutput"));
        assert!(!ll.contains("emu.out"));
        assert!(!ll.contains("emu.final"));
        // vt is SSA only: single pass-A predecessor uses the value directly.
        assert!(!ll.contains("%emu.vt = alloca"));
        assert!(!ll.contains("i32* %emu.vt"));
        assert!(!ll.contains("%emu.vtv = phi i32"));
        assert!(!ll.contains("load float"));
        // Sanitization is applied inline in Pass B before direct storeOutput.
        let pass_b = slice_between(&ll, "b.0:", "emu.done:");
        assert!(pass_b.contains("2139095040"));
        assert!(pass_b.contains("call void @dx.op.storeOutput.f32"));
        assert!(!pass_b.contains("select i1 %emu.valid"));

        // nan-free variant skips the sanitization check but still emits the
        // invalid-invocation NaN discard sentinel.
        let res_nf = convert_ms_to_pull_vs(MS_PULL_TRI, false).unwrap();
        assert!(!res_nf.nan_sanitized);
        assert!(!res_nf.ll.contains("2139095040"));
        assert!(res_nf.ll.contains("2143289344"));
        assert!(!res_nf.ll.contains("emu.out"));
    }
}

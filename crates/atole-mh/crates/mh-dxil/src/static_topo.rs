//! Static topology eligibility analyzer for `Tier-0 Indexed` / `TopologyCache`.
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`). Performs a conservative backward
//! SSA + local-`alloca` + control-dependence slice from every
//! `@dx.op.setMeshOutputCounts` and `@dx.op.emitIndices` call in a Mesh Shader
//! (`ms_6_5+`) LLVM 3.7 IR module to determine:
//!
//! 1. Whether output topology (primitive counts and triangle vertex indices) is
//!    independent of mutable UAVs, atomics, and Amplification Shader payloads.
//! 2. The exact sorted, deduplicated `(space, reg)` SRV and CBV bindings that
//!    feed topology — excluding per-frame camera/transform CBVs that only feed
//!    `storeVertexOutput`.
//! 3. Whether `setMeshOutputCounts` passes a compile-time constant primitive
//!    count (`const_prim_count`).

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::convert_ms::{parse_emit_indices, parse_set_mesh_counts, vs_mode_blocker};
use crate::ir::{
    disassemble_dxbc_to_ll, entry_fn_name, entry_info_of, label_of, lower_native16, md_items,
    md_ref, parse_int, shader_kind_of, IrModule,
};
use crate::DxilError;

/// Result of analyzing a Mesh Shader for static topology caching eligibility.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticTopologyInfo {
    pub eligible: bool,
    pub blocker: Option<String>,
    /// Sorted, deduplicated `(space, reg)` SRV bindings affecting topology.
    pub srv_bindings: Vec<(u32, u32)>,
    /// Sorted, deduplicated `(space, reg)` CBV bindings affecting topology.
    pub cbv_bindings: Vec<(u32, u32)>,
    pub uses_group_id: bool,
    /// `Some(p)` when every `setMeshOutputCounts` uses the same constant prim count `p`.
    pub const_prim_count: Option<u32>,
    pub max_verts: u32,
    pub max_prims: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResBinding {
    /// `0` = SRV, `1` = UAV, `2` = CBV, `3` = Sampler.
    class: u8,
    space: u32,
    reg: u32,
}

fn ineligible(mut info: StaticTopologyInfo, reason: impl Into<String>) -> StaticTopologyInfo {
    info.eligible = false;
    info.blocker = Some(reason.into());
    info
}

fn parse_res_table(m: &IrModule, res_ref: i64) -> HashMap<(u8, u32), ResBinding> {
    let mut map = HashMap::new();
    let Ok(res_tuple) = m.items_of(&format!("!{res_ref}")) else {
        return map;
    };
    // !dx.resources = !{ srvs, uavs, cbvs, samplers }
    for (class_idx, entry) in res_tuple.iter().take(4).enumerate() {
        let Ok(list) = m.list_of(entry) else {
            continue;
        };
        for item in list {
            let Some(rid) = md_ref(&item) else {
                continue;
            };
            let Ok(fields) = m.items_of(&format!("!{rid}")) else {
                continue;
            };
            if fields.len() < 5 {
                continue;
            }
            if let (Ok(id), Ok(space), Ok(reg)) = (
                parse_int(&fields[0]),
                parse_int(&fields[3]),
                parse_int(&fields[4]),
            ) {
                if id >= 0 && space >= 0 && reg >= 0 {
                    map.insert(
                        (class_idx as u8, id as u32),
                        ResBinding {
                            class: class_idx as u8,
                            space: space as u32,
                            reg: reg as u32,
                        },
                    );
                }
            }
        }
    }
    map
}

/// Parses `createHandleFromBinding(i32 217, %dx.types.ResBind { i32 lower, i32 upper, i32 space, i8 class }, ...)`
fn parse_handle_from_binding(rhs: &str) -> Option<(ResBinding, bool)> {
    let rest = rhs.split_once("@dx.op.createHandleFromBinding(")?.1;
    let brace_start = rest.find('{')?;
    let brace_end = rest[brace_start..].find('}')? + brace_start;
    let inner = &rest[brace_start + 1..brace_end];
    let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
    if parts.len() < 4 {
        return None;
    }
    let lower = parts[0].split_whitespace().last()?.parse::<u32>().ok()?;
    let upper = parts[1].split_whitespace().last()?.parse::<u32>().ok()?;
    let space = parts[2].split_whitespace().last()?.parse::<u32>().ok()?;
    let class = parts[3].split_whitespace().last()?.parse::<u8>().ok()?;
    let non_uniform = rest[brace_end..].contains("i1 true");
    let is_range = lower != upper;
    Some((
        ResBinding {
            class,
            space,
            reg: lower,
        },
        non_uniform || is_range,
    ))
}

/// Parses legacy `createHandle(i32 57, i8 class, i32 res_id, i32 index, i1 nonUniform)`
fn parse_legacy_create_handle(
    rhs: &str,
    res_table: &HashMap<(u8, u32), ResBinding>,
) -> Option<(Option<ResBinding>, bool)> {
    let rest = rhs.split_once("@dx.op.createHandle(")?.1;
    let end = rest.find(')')?;
    let parts: Vec<&str> = rest[..end].split(',').map(|s| s.trim()).collect();
    if parts.len() < 5 {
        return None;
    }
    let class = parts[1].split_whitespace().last()?.parse::<u8>().ok()?;
    let res_id = parts[2].split_whitespace().last()?.parse::<u32>().ok()?;
    let non_uniform = parts[4].contains("true");
    let binding = res_table.get(&(class, res_id)).copied();
    Some((binding, non_uniform))
}

fn collect_ssa_tokens(s: &str, out: &mut Vec<String>) {
    let code = s.split(';').next().unwrap_or(s);
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let mut j = i + 1;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || bytes[j] == b'.'
                    || bytes[j] == b'_'
                    || bytes[j] == b'$')
            {
                j += 1;
            }
            if j > i + 1 {
                out.push(code[i..j].to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
}

fn def_lhs(ln: &str) -> Option<String> {
    let t = ln.trim_start();
    if !t.starts_with('%') {
        return None;
    }
    let eq = t.find(" = ")?;
    let lhs = t[..eq].trim();
    if lhs.starts_with('%') && !lhs.contains(' ') {
        Some(lhs.to_string())
    } else {
        None
    }
}

/// Parses a `br` instruction's target labels and optional condition token.
fn parse_branch_targets(t: &str) -> (Option<String>, Vec<String>) {
    let mut targets = Vec::new();
    let mut cond = None;
    if let Some(rest) = t.strip_prefix("br ") {
        if let Some(after_i1) = rest.strip_prefix("i1 ") {
            if let Some((c, lbls)) = after_i1.split_once(',') {
                let c_tok = c.trim();
                if c_tok.starts_with('%') {
                    cond = Some(c_tok.to_string());
                }
                for part in lbls.split(',') {
                    if let Some(l) = part.trim().strip_prefix("label ") {
                        targets.push(l.trim().to_string());
                    }
                }
            }
        } else if let Some(l) = rest.strip_prefix("label ") {
            targets.push(l.trim().to_string());
        }
    } else if t.starts_with("switch ") {
        if let Some(comma) = t.find(',') {
            let head = t[7..comma].trim();
            if let Some(tok) = head.split_whitespace().last() {
                if tok.starts_with('%') {
                    cond = Some(tok.to_string());
                }
            }
        }
        let mut rest = t;
        while let Some(pos) = rest.find("label ") {
            let after = &rest[pos + 6..];
            let end = after
                .bytes()
                .position(|b| b == b']' || b == b',' || b.is_ascii_whitespace())
                .unwrap_or(after.len());
            if end > 0 {
                targets.push(after[..end].to_string());
            }
            rest = &after[end..];
        }
    }
    (cond, targets)
}

/// Analyzes raw DXBC bytecode containing a Mesh Shader (`ms_6_5+`) for static
/// topology eligibility.
pub fn analyze_static_topology_eligibility_from_dxbc(
    dxbc: &[u8],
) -> Result<StaticTopologyInfo, DxilError> {
    let ll = disassemble_dxbc_to_ll(dxbc)?;
    analyze_static_topology_eligibility(&ll)
}

/// Analyzes LLVM 3.7 IR text of a Mesh Shader (`ms_6_5+`) for static topology
/// eligibility. Malformed IR returns `Err`; well-formed but unsupported shaders
/// return `Ok(StaticTopologyInfo { eligible: false, blocker: Some(..), .. })`.
pub fn analyze_static_topology_eligibility(
    ms_ll_raw: &str,
) -> Result<StaticTopologyInfo, DxilError> {
    let ms_ll = lower_native16(ms_ll_raw)?;
    let m = IrModule::parse(&ms_ll);
    let mut info = StaticTopologyInfo::default();

    let sk = shader_kind_of(&m)?;
    if sk.kind != "ms" {
        return Ok(ineligible(info, format!("not a mesh shader ({})", sk.kind)));
    }
    if sk.major < 6 || (sk.major == 6 && sk.minor < 5) {
        return Ok(ineligible(info, "mesh shader below SM 6.5"));
    }

    let ei = entry_info_of(&m)?;
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let mut ms_state: Option<Vec<String>> = None;
    let mut i = 0;
    while i + 1 < props.len() {
        if parse_int(&props[i])? == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            ms_state = md_items(m.md_at(r)?)?;
        }
        i += 2;
    }
    let st = ms_state
        .filter(|s| s.len() >= 4)
        .ok_or_else(|| DxilError::InvalidIr("mesh shader state incomplete".into()))?;
    let max_verts = parse_int(&st[1])?;
    let max_prims = parse_int(&st[2])?;
    let topo_raw = parse_int(&st[3])?;
    let payload_bytes = if st.len() >= 5 { parse_int(&st[4])? } else { 0 };
    info.max_verts = max_verts.max(0) as u32;
    info.max_prims = max_prims.max(0) as u32;

    if topo_raw != 2 {
        return Ok(ineligible(info, format!("non-triangle topology ({topo_raw})")));
    }
    if payload_bytes > 0 {
        return Ok(ineligible(info, "uses amplification shader payload"));
    }
    if max_verts <= 0 || max_prims <= 0 || max_verts > 65535 {
        return Ok(ineligible(info, "mesh output bounds out of range"));
    }
    if let Some(blocker) = vs_mode_blocker(&ms_ll)? {
        return Ok(ineligible(info, format!("vs_mode_blocker: {blocker}")));
    }

    let res_table = md_ref(&ei.eitems[3])
        .map(|r| parse_res_table(&m, r))
        .unwrap_or_default();

    let fn_name = entry_fn_name(&ei.eitems[0])?;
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
    let body = &m.lines[start + 1..end];

    // Check for AS payload op anywhere in the entry body.
    if body.iter().any(|ln| ln.contains("@dx.op.getMeshPayload")) {
        return Ok(ineligible(info, "calls getMeshPayload"));
    }

    // Build basic blocks, predecessor map, SSA def map, and local alloca stores.
    let mut def_line: HashMap<String, usize> = HashMap::new();
    let mut alloca_stores: HashMap<String, Vec<usize>> = HashMap::new();
    let mut block_of_line: Vec<String> = vec!["%0".to_string(); body.len()];
    let mut block_term_cond: HashMap<String, String> = HashMap::new();
    let mut preds: HashMap<String, Vec<String>> = HashMap::new();
    let mut cur_blk = "%0".to_string();

    for (idx, ln) in body.iter().enumerate() {
        if let Some(lbl) = label_of(ln) {
            cur_blk = lbl;
            block_of_line[idx] = cur_blk.clone();
            continue;
        }
        block_of_line[idx] = cur_blk.clone();
        if let Some(lhs) = def_lhs(ln) {
            def_line.insert(lhs, idx);
        }
        let code = ln.split(';').next().unwrap_or(ln).trim();
        if code.starts_with("store ") {
            if let Some(comma) = code.rfind(',') {
                let dst = code[comma + 1..].trim();
                let ptr_tok = dst.split_whitespace().last().unwrap_or("");
                if ptr_tok.starts_with('%') {
                    alloca_stores
                        .entry(ptr_tok.to_string())
                        .or_default()
                        .push(idx);
                }
            }
        }
        if code.starts_with("br ") || code.starts_with("switch ") {
            let (cond, targets) = parse_branch_targets(code);
            if let Some(c) = cond {
                block_term_cond.insert(cur_blk.clone(), c);
            }
            for tgt in targets {
                let list = preds.entry(tgt).or_default();
                if !list.contains(&cur_blk) {
                    list.push(cur_blk.clone());
                }
            }
        }
    }

    // Seed backward slice with setMeshOutputCounts, emitIndices, and their blocks.
    let mut work_vals: Vec<String> = Vec::new();
    let mut work_blks: Vec<String> = Vec::new();
    let mut seen_lines: HashSet<usize> = HashSet::new();
    let mut seen_blks: HashSet<String> = HashSet::new();
    let mut const_prims: Option<u32> = None;
    let mut prim_count_varies = false;
    let mut saw_emit = false;
    let mut saw_counts = false;

    for (idx, ln) in body.iter().enumerate() {
        let code = ln.split(';').next().unwrap_or(ln).trim();
        if let Some((_nv, np)) = parse_set_mesh_counts(code) {
            saw_counts = true;
            if let Ok(p) = np.parse::<u32>() {
                match const_prims {
                    None => const_prims = Some(p),
                    Some(prev) if prev != p => prim_count_varies = true,
                    Some(_) => {}
                }
            } else {
                prim_count_varies = true;
            }
            seen_lines.insert(idx);
            collect_ssa_tokens(code, &mut work_vals);
            if seen_blks.insert(block_of_line[idx].clone()) {
                work_blks.push(block_of_line[idx].clone());
            }
        } else if parse_emit_indices(code).is_some() {
            saw_emit = true;
            seen_lines.insert(idx);
            collect_ssa_tokens(code, &mut work_vals);
            if seen_blks.insert(block_of_line[idx].clone()) {
                work_blks.push(block_of_line[idx].clone());
            }
        }
    }

    if !saw_counts || !saw_emit {
        return Ok(ineligible(info, "missing setMeshOutputCounts or emitIndices"));
    }

    let mut srv_set: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut cbv_set: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut seen_vals: HashSet<String> = HashSet::new();
    let mut uses_group_id = false;

    // Conservative transitive closure over SSA defs, local allocas, and controlling branches.
    loop {
        while let Some(blk) = work_blks.pop() {
            if let Some(p_list) = preds.get(&blk) {
                for p in p_list {
                    if let Some(cond) = block_term_cond.get(p) {
                        work_vals.push(cond.clone());
                    }
                    if seen_blks.insert(p.clone()) {
                        work_blks.push(p.clone());
                    }
                }
            }
        }

        let Some(val) = work_vals.pop() else {
            break;
        };
        if !seen_vals.insert(val.clone()) {
            continue;
        }
        let Some(&idx) = def_line.get(&val) else {
            continue;
        };
        if !seen_lines.insert(idx) {
            continue;
        }
        if seen_blks.insert(block_of_line[idx].clone()) {
            work_blks.push(block_of_line[idx].clone());
        }
        let code = body[idx].split(';').next().unwrap_or(&body[idx]).trim();
        let rhs = code.split_once(" = ").map(|(_, r)| r.trim()).unwrap_or(code);

        if rhs.contains("@dx.op.groupId.") || rhs.contains("@dx.op.threadId.") {
            uses_group_id = true;
        }
        if rhs.contains("@dx.op.atomicBinOp")
            || rhs.contains("@dx.op.atomicCompareExchange")
            || rhs.contains("@dx.op.bufferUpdateCounter")
            || rhs.contains("@dx.op.rawBufferStore")
            || rhs.contains("@dx.op.bufferStore")
        {
            return Ok(ineligible(info, "mutable UAV or atomic op in topology slice"));
        }
        if rhs.contains("@dx.op.createHandleFromBinding(") {
            let Some((rb, dynamic_idx)) = parse_handle_from_binding(rhs) else {
                return Ok(ineligible(info, "unresolved createHandleFromBinding"));
            };
            if dynamic_idx {
                return Ok(ineligible(info, "dynamic/non-uniform resource handle in topology slice"));
            }
            match rb.class {
                0 => {
                    srv_set.insert((rb.space, rb.reg));
                }
                2 => {
                    cbv_set.insert((rb.space, rb.reg));
                }
                1 => {
                    return Ok(ineligible(info, "UAV resource feeds topology"));
                }
                _ => {
                    return Ok(ineligible(info, "unsupported resource class in topology slice"));
                }
            }
            continue;
        }
        if rhs.contains("@dx.op.createHandle(") {
            let Some((rb_opt, dynamic_idx)) = parse_legacy_create_handle(rhs, &res_table) else {
                return Ok(ineligible(info, "unresolved legacy createHandle"));
            };
            if dynamic_idx {
                return Ok(ineligible(info, "non-uniform legacy handle in topology slice"));
            }
            let Some(rb) = rb_opt else {
                return Ok(ineligible(info, "resource id missing from !dx.resources"));
            };
            match rb.class {
                0 => {
                    srv_set.insert((rb.space, rb.reg));
                }
                2 => {
                    cbv_set.insert((rb.space, rb.reg));
                }
                1 => {
                    return Ok(ineligible(info, "UAV resource feeds topology"));
                }
                _ => {
                    return Ok(ineligible(info, "unsupported resource class in topology slice"));
                }
            }
            continue;
        }
        // If loading from a local alloca/GEP, also pull in every store to that pointer.
        if let Some(stores) = alloca_stores.get(&val) {
            for &sidx in stores {
                if seen_lines.insert(sidx) {
                    let sc = body[sidx].split(';').next().unwrap_or(&body[sidx]);
                    collect_ssa_tokens(sc, &mut work_vals);
                }
            }
        }
        collect_ssa_tokens(rhs, &mut work_vals);
    }

    info.eligible = true;
    info.srv_bindings = srv_set.into_iter().collect();
    info.cbv_bindings = cbv_set.into_iter().collect();
    info.uses_group_id = uses_group_id;
    info.const_prim_count = if prim_count_varies { None } else { const_prims };
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNTH_STATIC_MS: &str = r#"target datalayout = "e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64"
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
%dx.types.ResBind = type { i32, i32, i32, i8 }
%dx.types.ResourceProperties = type { i32, i32 }
%dx.types.ResRet.i32 = type { i32, i32, i32, i32, i32 }
%dx.types.CBufRet.f32 = type { float, float, float, float }
define void @main() {
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)
  %h_srv_r = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind { i32 2, i32 2, i32 0, i8 0 }, i32 2, i1 false)
  %h_srv = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %h_srv_r, %dx.types.ResourceProperties { i32 11, i32 0 })
  %h_cam_r = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind { i32 0, i32 0, i32 0, i8 2 }, i32 0, i1 false)
  %h_cam = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %h_cam_r, %dx.types.ResourceProperties { i32 13, i32 64 })
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 96)
  %cam = call %dx.types.CBufRet.f32 @dx.op.cbufferLoadLegacy.f32(i32 59, %dx.types.Handle %h_cam, i32 0)
  %cx = extractvalue %dx.types.CBufRet.f32 %cam, 0
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %cx, i32 %tid)
  %ld = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %h_srv, i32 %tid, i32 undef, i8 7, i32 4)
  %i0 = extractvalue %dx.types.ResRet.i32 %ld, 0
  %i1 = extractvalue %dx.types.ResRet.i32 %ld, 1
  %i2 = extractvalue %dx.types.ResRet.i32 %ld, 2
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 %i0, i32 %i1, i32 %i2)
  ret void
}
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)
declare %dx.types.Handle @dx.op.createHandleFromBinding(i32, %dx.types.ResBind, i32, i1)
declare %dx.types.Handle @dx.op.annotateHandle(i32, %dx.types.Handle, %dx.types.ResourceProperties)
declare %dx.types.CBufRet.f32 @dx.op.cbufferLoadLegacy.f32(i32, %dx.types.Handle, i32)
declare %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32, %dx.types.Handle, i32, i32, i8, i32)
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)
!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1}
!0 = !{!"ms", i32 6, i32 6}
!1 = !{void ()* @main, !"main", !2, null, !4}
!2 = !{null, !3, null}
!3 = !{!5}
!4 = !{i32 0, i64 0, i32 9, !6}
!5 = !{i32 0, !"SV_Position", i8 9, i8 3, !7, i8 0, i32 1, i8 4, i32 0, i8 0, null}
!6 = !{!8, i32 64, i32 126, i32 2, i32 0}
!7 = !{i32 0}
!8 = !{i32 128, i32 1, i32 1}
"#;

    #[test]
    fn static_topo_excludes_camera_cbv_and_captures_srv_and_const_prims() {
        let info = analyze_static_topology_eligibility(SYNTH_STATIC_MS).unwrap();
        assert!(info.eligible, "blocker={:?}", info.blocker);
        assert_eq!(info.srv_bindings, vec![(0, 2)]);
        assert!(info.cbv_bindings.is_empty(), "camera CBV b0 must be excluded");
        assert_eq!(info.const_prim_count, Some(96));
        assert_eq!(info.max_verts, 64);
        assert_eq!(info.max_prims, 126);
    }

    #[test]
    fn static_topo_rejects_uav_in_topology_slice() {
        let uav_ms = SYNTH_STATIC_MS.replace(
            "%dx.types.ResBind { i32 2, i32 2, i32 0, i8 0 }",
            "%dx.types.ResBind { i32 2, i32 2, i32 0, i8 1 }",
        );
        let info = analyze_static_topology_eligibility(&uav_ms).unwrap();
        assert!(!info.eligible);
        assert!(info.blocker.as_deref().unwrap_or("").contains("UAV"));
    }

    #[test]
    fn static_topo_rejects_as_payload() {
        let as_ms = SYNTH_STATIC_MS.replace(
            "!6 = !{!8, i32 64, i32 126, i32 2, i32 0}",
            "!6 = !{!8, i32 64, i32 126, i32 2, i32 16}",
        );
        let info = analyze_static_topology_eligibility(&as_ms).unwrap();
        assert!(!info.eligible);
    }

    #[test]
    fn static_topo_ms_game_fixture_if_present() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/hito6_prof/ms_game.dxil");
        if !path.exists() {
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let info = analyze_static_topology_eligibility_from_dxbc(&bytes).unwrap();
        assert!(info.eligible, "blocker={:?}", info.blocker);
        assert!(info.srv_bindings.is_empty());
        assert!(info.cbv_bindings.is_empty());
        assert!(info.uses_group_id);
        assert_eq!(info.const_prim_count, None);
        assert_eq!(info.max_verts, 64);
        assert_eq!(info.max_prims, 98);
    }

    #[test]
    fn static_topo_official_samples_if_present() {
        for sample in ["MeshletRender", "MeshletInstancing"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../build/hito6_samples/{sample}/bin/MeshletMS.cso"));
            if !path.exists() {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let info = analyze_static_topology_eligibility_from_dxbc(&bytes).unwrap();
            println!("{sample}: {info:?}");
            assert!(info.eligible, "{sample} blocker={:?}", info.blocker);
        }
    }
}

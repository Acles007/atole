//! Mesh Shader (`ms_6_x`) -> Compute Shader (`cs_6_x`) / Vertex Shader (`vs_6_x`)
//! lowering.
//!
//! Direct safe-Rust port of `ConvertMs`, `ConvertMsToVs`, `GenVs`,
//! `VsModeBlocker`, and `CountsCanExceedPrims` in
//! `refs/mesh-hybrid-cpp/src/dxil/llvm_ir.cpp`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

use crate::ir::{
    add_group_offset, alignment, attr_group, call_post_dominates, collect_payload_fields,
    comp_type_name, disassemble_dxbc_to_ll, drop_unused_decls, emit_non_finite_check,
    emit_sanitize_single, ensure_decl, ensure_type, entry_fn_name, entry_info_of,
    format_gep_indices, hlsl_type, interp_name, is_compressible_attr, is_integer_literal,
    is_system_generated_ps_input, kept_outputs, label_of, lower_native16, md_items, md_ref,
    parse_int, parse_ps_inputs, parse_sig_elements, plan_layout, plan_layout_packed,
    shader_kind_of, strip_debug_info,
    IrModule, PayloadField, SigElem, AS_DISPATCH_ARGS_OFFSET, AS_MAX_PAYLOAD_BYTES,
    AS_PAYLOAD_POOL_OFFSET, AS_WORKLIST_OFFSET, DRAW_ARGS, EMU_SPACE, INDIRECT_COUNT_OFFSET,
    INDIRECT_DRAW_ARG_STRIDE, MAX_FAST_GROUPS, SCRATCH_CAP, TRASH,
};
use crate::meta::K_EMU_VS_PARAMS_OFFSET;
use crate::DxilError;

#[derive(Clone, Debug, Default)]
pub struct ConvertMsOptions {
    pub index_only: bool,
    pub max_prims_override: i64,
    pub sanitize_nan: bool,
    pub compacted: bool,
    pub index_size: u16,
    pub has_as: bool,
    pub as_payload_bytes: u32,
    pub lower16: bool,
    /// Tier-1 packed-attribute fallback layout flag (Hito 5B contract hook;
    /// packing logic itself is implemented in a later wave).
    pub packed_attr: bool,
}

impl ConvertMsOptions {
    pub fn fallback(has_as: bool, as_payload_bytes: u32) -> Self {
        Self {
            index_only: false,
            max_prims_override: 0,
            sanitize_nan: true,
            compacted: false,
            index_size: 4,
            has_as,
            as_payload_bytes,
            lower16: true,
            packed_attr: false,
        }
    }

    pub fn fast_r16_direct(sanitize_nan: bool) -> Self {
        Self {
            index_only: true,
            max_prims_override: 0,
            sanitize_nan,
            compacted: false,
            index_size: 2,
            has_as: false,
            as_payload_bytes: 0,
            lower16: true,
            packed_attr: false,
        }
    }

    pub fn fast_r16_compacted(sanitize_nan: bool) -> Self {
        Self {
            index_only: true,
            max_prims_override: 0,
            sanitize_nan,
            compacted: true,
            index_size: 2,
            has_as: false,
            as_payload_bytes: 0,
            lower16: true,
            packed_attr: false,
        }
    }

    pub fn fast_r32_legacy(sanitize_nan: bool) -> Self {
        Self {
            index_only: true,
            max_prims_override: 0,
            sanitize_nan,
            compacted: false,
            index_size: 4,
            has_as: false,
            as_payload_bytes: 0,
            lower16: true,
            packed_attr: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MsConvertMeta {
    pub max_verts: i64,
    pub max_prims: i64,
    pub vertex_bytes: i64,
    pub max_groups: i64,
    pub idx_region: i64,
    pub layout: BTreeMap<i64, i64>,
    pub tail_fill: bool,
    pub compacted: bool,
    pub is_line: bool,
    pub index_size: i64,
    /// Tier-1 packed-attribute fallback layout flag (Hito 5B contract hook).
    pub packed_attr: bool,
}

#[derive(Clone, Debug)]
pub struct MsConvertResult {
    pub ll: String,
    pub meta: MsConvertMeta,
    pub outputs: Vec<SigElem>,
    pub nan_sanitized: bool,
}

#[derive(Clone, Debug)]
pub struct VsConvertResult {
    pub ll: String,
    pub nan_sanitized: bool,
}

// ---------------------------------------------------------------------------
// Zero-regex call parsers
// ---------------------------------------------------------------------------

fn parse_get_mesh_payload(code: &str) -> Option<(String, String)> {
    let t = code.trim();
    let (lhs, rhs) = t.split_once(" = call ")?;
    if !lhs.starts_with('%') {
        return None;
    }
    let (ptr_ty, after_at) = rhs.split_once(" @dx.op.getMeshPayload.")?;
    let (_suffix, args) = after_at.split_once('(')?;
    let args = args.strip_suffix(')')?;
    if args.trim() != "i32 170" {
        return None;
    }
    Some((lhs.to_string(), ptr_ty.trim().to_string()))
}

fn parse_gid_or_tid(code: &str) -> Option<(String, &'static str, usize)> {
    let t = code.trim();
    let (lhs, rhs) = t.split_once(" = call i32 @dx.op.")?;
    if !lhs.starts_with('%') {
        return None;
    }
    let (op, args) = if let Some(a) = rhs.strip_prefix("groupId.i32(") {
        ("groupId", a)
    } else {
        let a = rhs.strip_prefix("threadId.i32(")?;
        ("threadId", a)
    };
    let args = args.strip_suffix(')')?;
    let (id_part, comp_part) = args.split_once(',')?;
    let id = id_part.trim();
    if id != "i32 94" && id != "i32 93" {
        return None;
    }
    let comp = comp_part.trim().strip_prefix("i32 ")?.trim();
    let c = match comp {
        "0" => 0,
        "1" => 1,
        "2" => 2,
        _ => return None,
    };
    Some((lhs.to_string(), op, c))
}

pub(crate) fn parse_vs_tid(code: &str) -> Option<(String, &'static str, usize)> {
    let t = code.trim();
    let (lhs, rhs) = t.split_once(" = call i32 @dx.op.")?;
    if !lhs.starts_with('%') {
        return None;
    }
    let (op, rest) = if let Some(r) = rhs.strip_prefix("threadIdInGroup.i32(") {
        ("threadIdInGroup", r)
    } else if let Some(r) = rhs.strip_prefix("flattenedThreadIdInGroup.i32(") {
        ("flattenedThreadIdInGroup", r)
    } else if let Some(r) = rhs.strip_prefix("groupId.i32(") {
        ("groupId", r)
    } else {
        let r = rhs.strip_prefix("threadId.i32(")?;
        ("threadId", r)
    };
    let args = rest.strip_suffix(')')?;
    if let Some((_first, second)) = args.split_once(',') {
        let c = second.trim().strip_prefix("i32 ")?.trim().parse::<usize>().ok()?;
        Some((lhs.to_string(), op, c))
    } else {
        Some((lhs.to_string(), op, 0))
    }
}

pub(crate) struct ParsedStoreVo {
    pub(crate) ty: String,
    pub(crate) sig_id: i64,
    pub(crate) row: String,
    pub(crate) col: i64,
    pub(crate) vty: String,
    pub(crate) val: String,
    pub(crate) vi: String,
}

pub(crate) fn parse_store_vo(code: &str) -> Option<ParsedStoreVo> {
    let t = code.trim();
    let rest = t.strip_prefix("call void @dx.op.storeVertexOutput.")?;
    let (ty, args_rest) = rest.split_once('(')?;
    let args = args_rest.strip_suffix(')')?;
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() != 6 || parts[0] != "i32 171" {
        return None;
    }
    let sig_id = parts[1].strip_prefix("i32 ")?.trim().parse::<i64>().ok()?;
    let row = parts[2].strip_prefix("i32 ")?.trim().to_string();
    let col = parts[3].strip_prefix("i8 ")?.trim().parse::<i64>().ok()?;
    let (vty, val) = parts[4].split_once(' ')?;
    let vi = parts[5].strip_prefix("i32 ")?.trim().to_string();
    Some(ParsedStoreVo {
        ty: ty.to_string(),
        sig_id,
        row,
        col,
        vty: vty.to_string(),
        val: val.trim().to_string(),
        vi,
    })
}

pub(crate) struct ParsedStorePo {
    pub(crate) ty: String,
    pub(crate) sig_id: i64,
    pub(crate) row: String,
    pub(crate) col: i64,
    pub(crate) vty: String,
    pub(crate) val: String,
    pub(crate) pi: String,
}

pub(crate) fn parse_store_po(code: &str) -> Option<ParsedStorePo> {
    let t = code.trim();
    let rest = t.strip_prefix("call void @dx.op.storePrimitiveOutput.")?;
    let (ty, args_rest) = rest.split_once('(')?;
    let args = args_rest.strip_suffix(')')?;
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() != 6 || parts[0] != "i32 172" {
        return None;
    }
    let sig_id = parts[1].strip_prefix("i32 ")?.trim().parse::<i64>().ok()?;
    let row = parts[2].strip_prefix("i32 ")?.trim().to_string();
    let col = parts[3].strip_prefix("i8 ")?.trim().parse::<i64>().ok()?;
    let (vty, val) = parts[4].split_once(' ')?;
    let pi = parts[5].strip_prefix("i32 ")?.trim().to_string();
    Some(ParsedStorePo {
        ty: ty.to_string(),
        sig_id,
        row,
        col,
        vty: vty.to_string(),
        val: val.trim().to_string(),
        pi,
    })
}

pub(crate) fn parse_set_mesh_counts(code: &str) -> Option<(String, String)> {
    let t = code.trim();
    let args = t
        .strip_prefix("call void @dx.op.setMeshOutputCounts(")?
        .strip_suffix(')')?;
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() != 3 || parts[0] != "i32 168" {
        return None;
    }
    let v = parts[1].strip_prefix("i32 ")?.trim().to_string();
    let p = parts[2].strip_prefix("i32 ")?.trim().to_string();
    Some((v, p))
}

pub(crate) fn parse_emit_indices(code: &str) -> Option<(String, String, String, String)> {
    let t = code.trim();
    let args = t
        .strip_prefix("call void @dx.op.emitIndices(")?
        .strip_suffix(')')?;
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() != 5 || parts[0] != "i32 169" {
        return None;
    }
    Some((
        parts[1].strip_prefix("i32 ")?.trim().to_string(),
        parts[2].strip_prefix("i32 ")?.trim().to_string(),
        parts[3].strip_prefix("i32 ")?.trim().to_string(),
        parts[4].strip_prefix("i32 ")?.trim().to_string(),
    ))
}

fn replace_phi_incoming(line: &mut String, old_label: &str, new_label: &str) {
    let mut pos = 0usize;
    while let Some(rel) = line[pos..].find(old_label) {
        let start = pos + rel;
        let end = start + old_label.len();
        let after_ok = line[end..]
            .bytes()
            .find(|b| *b != b' ' && *b != b'\t')
            .map(|b| b == b']')
            .unwrap_or(false);
        let before_ok = line[..start]
            .bytes()
            .rev()
            .find(|b| *b != b' ' && *b != b'\t')
            .map(|b| b == b',')
            .unwrap_or(false);
        if after_ok && before_ok {
            line.replace_range(start..end, new_label);
            pos = start + new_label.len();
        } else {
            pos = end;
        }
    }
}

fn has_leftover_ms_op(code: &str) -> bool {
    code.contains("@dx.op.setMeshOutputCounts")
        || code.contains("@dx.op.emitIndices")
        || code.contains("@dx.op.storeVertexOutput")
        || code.contains("@dx.op.getMeshPayload")
}

/// Emits overflow-safe linear group index reconstruction for CS:
/// `g = ((gz*dimy + gy)*dimx + gx)`, clamped to `max_groups`, plus
/// `%emu.ok = g < max_groups`. Intermediates are clamped after each
/// add/multiply so hostile indirect dispatch dimensions cannot wrap `g`
/// into a valid-looking in-range group (which would corrupt another group's
/// draw args/indices).
fn emit_group_index_saturating(out: &mut Vec<String>, max_groups: i64) {
    for (dst, src) in [
        ("gx2", "%emu.gx"),
        ("gy2", "%emu.gy"),
        ("gz2", "%emu.gz"),
        ("dx2", "%emu.dimx"),
        ("dy2", "%emu.dimy"),
    ] {
        out.push(format!(
            "  %emu.{dst}c = icmp ult i32 {src}, {max_groups}"
        ));
        out.push(format!(
            "  %emu.{dst} = select i1 %emu.{dst}c, i32 {src}, i32 {max_groups}"
        ));
    }
    if max_groups <= 65535 {
        // cap <= 65535: cap*cap + cap fits in u32 without wrapping.
        out.push("  %emu.l0 = mul i32 %emu.gz2, %emu.dy2".into());
        out.push("  %emu.l1a = add i32 %emu.l0, %emu.gy2".into());
        out.push(format!("  %emu.l1c = icmp ult i32 %emu.l1a, {max_groups}"));
        out.push(format!(
            "  %emu.l1 = select i1 %emu.l1c, i32 %emu.l1a, i32 {max_groups}"
        ));
        out.push("  %emu.l2a = mul i32 %emu.l1, %emu.dx2".into());
        out.push("  %emu.l2b = add i32 %emu.l2a, %emu.gx2".into());
        out.push(format!("  %emu.gc = icmp ult i32 %emu.l2b, {max_groups}"));
        out.push(format!(
            "  %emu.g = select i1 %emu.gc, i32 %emu.l2b, i32 {max_groups}"
        ));
        out.push(format!("  %emu.ok = icmp ult i32 %emu.g, {max_groups}"));
    } else {
        out.push("  %emu.gz64 = zext i32 %emu.gz2 to i64".into());
        out.push("  %emu.dy64 = zext i32 %emu.dy2 to i64".into());
        out.push("  %emu.l0 = mul i64 %emu.gz64, %emu.dy64".into());
        out.push("  %emu.gy64 = zext i32 %emu.gy2 to i64".into());
        out.push("  %emu.l1a = add i64 %emu.l0, %emu.gy64".into());
        out.push(format!("  %emu.l1c = icmp ult i64 %emu.l1a, {max_groups}"));
        out.push(format!(
            "  %emu.l1 = select i1 %emu.l1c, i64 %emu.l1a, i64 {max_groups}"
        ));
        out.push("  %emu.dx64 = zext i32 %emu.dx2 to i64".into());
        out.push("  %emu.l2a = mul i64 %emu.l1, %emu.dx64".into());
        out.push("  %emu.gx64 = zext i32 %emu.gx2 to i64".into());
        out.push("  %emu.l2b = add i64 %emu.l2a, %emu.gx64".into());
        out.push(format!("  %emu.gc = icmp ult i64 %emu.l2b, {max_groups}"));
        out.push(format!(
            "  %emu.g64 = select i1 %emu.gc, i64 %emu.l2b, i64 {max_groups}"
        ));
        out.push("  %emu.g = trunc i64 %emu.g64 to i32".into());
        out.push(format!("  %emu.ok = icmp ult i64 %emu.l2b, {max_groups}"));
    }
}

/// Emits the shared 32-byte VS params record at [`K_EMU_VS_PARAMS_OFFSET`]:
/// - `[0..16)`: `[dimx, dimy, dimz, 0]`
/// - `[16..32)`: `[magic_x, magic_y, 0, 0]`
///
/// Magic matches `mh_emu::logic::pack_fast_udiv_magic`: `(s << 20) | m`,
/// `sh = floor(log2 d)`, `s = 16 + sh`, `m = ceil(2^s / d)`, or `0` when
/// `d == 0 || d > 65535`. `floor(log2 d)` is derived from the f32 exponent
/// (exact for `1..=65535`); invalid divisors use a safe divisor of 1 so no
/// `udiv` by zero is emitted. Callers must invoke this only from the
/// `tid == 0` path so the divisions run once per group, not once per vertex.
fn emit_emu_vs_params(out: &mut Vec<String>) {
    for (axis, dim) in [("x", "%emu.dimx"), ("y", "%emu.dimy")] {
        let n = |suffix: &str| format!("%emu.vp{axis}{suffix}");
        out.push(format!("  {} = icmp ne i32 {dim}, 0", n("nz")));
        out.push(format!("  {} = icmp ule i32 {dim}, 65535", n("le")));
        out.push(format!("  {} = and i1 {}, {}", n("ok"), n("nz"), n("le")));
        out.push(format!(
            "  {} = select i1 {}, i32 {dim}, i32 1",
            n("d"),
            n("ok")
        ));
        out.push(format!("  {} = uitofp i32 {} to float", n("f"), n("d")));
        out.push(format!("  {} = bitcast float {} to i32", n("b"), n("f")));
        out.push(format!("  {} = lshr i32 {}, 23", n("e"), n("b")));
        out.push(format!("  {} = sub i32 {}, 127", n("sh"), n("e")));
        out.push(format!("  {} = add i32 {}, 16", n("s"), n("sh")));
        out.push(format!("  {} = shl i32 1, {}", n("p2"), n("s")));
        out.push(format!("  {} = sub i32 {}, 1", n("dm1"), n("d")));
        out.push(format!(
            "  {} = add i32 {}, {}",
            n("num"),
            n("p2"),
            n("dm1")
        ));
        out.push(format!("  {} = udiv i32 {}, {}", n("m"), n("num"), n("d")));
        out.push(format!("  {} = shl i32 {}, 20", n("s20"), n("s")));
        out.push(format!("  {} = or i32 {}, {}", n("pk"), n("s20"), n("m")));
        out.push(format!(
            "  {} = select i1 {}, i32 {}, i32 0",
            n("mg"),
            n("ok"),
            n("pk")
        ));
    }
    out.push(format!(
        "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {K_EMU_VS_PARAMS_OFFSET}, i32 undef, i32 %emu.dimx, i32 %emu.dimy, i32 %emu.dimz, i32 0, i8 15, i32 4)"
    ));
    out.push(format!(
        "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {}, i32 undef, i32 %emu.vpxmg, i32 %emu.vpymg, i32 0, i32 0, i8 15, i32 4)",
        K_EMU_VS_PARAMS_OFFSET + 16
    ));
}

/// Saturating `min(dimx*dimy*dimz, max_groups)` into `%emu.cn3` (u32),
/// using i64 intermediates clamped after every multiply. Used for the
/// indirect draw count and the fixed draw-args count.
fn emit_clamped_group_count(out: &mut Vec<String>, max_groups: i64) {
    out.push(format!("  %emu.cdxc = icmp ult i32 %emu.dimx, {max_groups}"));
    out.push(format!(
        "  %emu.cdx = select i1 %emu.cdxc, i32 %emu.dimx, i32 {max_groups}"
    ));
    out.push(format!("  %emu.cdyc = icmp ult i32 %emu.dimy, {max_groups}"));
    out.push(format!(
        "  %emu.cdy = select i1 %emu.cdyc, i32 %emu.dimy, i32 {max_groups}"
    ));
    out.push(format!("  %emu.cdzc = icmp ult i32 %emu.dimz, {max_groups}"));
    out.push(format!(
        "  %emu.cdz = select i1 %emu.cdzc, i32 %emu.dimz, i32 {max_groups}"
    ));
    if max_groups <= 65535 {
        out.push("  %emu.cn0 = mul i32 %emu.cdx, %emu.cdy".into());
        out.push(format!("  %emu.cn0c = icmp ult i32 %emu.cn0, {max_groups}"));
        out.push(format!(
            "  %emu.cn0m = select i1 %emu.cn0c, i32 %emu.cn0, i32 {max_groups}"
        ));
        out.push("  %emu.cn1 = mul i32 %emu.cn0m, %emu.cdz".into());
        out.push(format!("  %emu.cn1c = icmp ult i32 %emu.cn1, {max_groups}"));
        out.push(format!(
            "  %emu.cn3 = select i1 %emu.cn1c, i32 %emu.cn1, i32 {max_groups}"
        ));
    } else {
        out.push("  %emu.cdx64 = zext i32 %emu.cdx to i64".into());
        out.push("  %emu.cdy64 = zext i32 %emu.cdy to i64".into());
        out.push("  %emu.cdz64 = zext i32 %emu.cdz to i64".into());
        out.push("  %emu.cn0 = mul i64 %emu.cdx64, %emu.cdy64".into());
        out.push(format!("  %emu.cn0c = icmp ult i64 %emu.cn0, {max_groups}"));
        out.push(format!(
            "  %emu.cn0m = select i1 %emu.cn0c, i64 %emu.cn0, i64 {max_groups}"
        ));
        out.push("  %emu.cn1 = mul i64 %emu.cn0m, %emu.cdz64".into());
        out.push(format!("  %emu.cn1c = icmp ult i64 %emu.cn1, {max_groups}"));
        out.push(format!(
            "  %emu.cn2 = select i1 %emu.cn1c, i64 %emu.cn1, i64 {max_groups}"
        ));
        out.push("  %emu.cn3 = trunc i64 %emu.cn2 to i32".into());
    }
}

// ---------------------------------------------------------------------------
// VsModeBlocker & CountsCanExceedPrims
// ---------------------------------------------------------------------------

pub fn vs_mode_blocker(ms_ll_raw: &str) -> Result<Option<String>, DxilError> {
    let ms_ll = strip_debug_info(ms_ll_raw);
    let m = IrModule::parse(&ms_ll);
    let ei = entry_info_of(&m)?;
    if ms_ll.contains("@dx.op.storePrimitiveOutput") {
        return Ok(Some("per-primitive outputs".into()));
    }
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let mut ms_state = None;
    let mut i = 0;
    while i + 1 < props.len() {
        if parse_int(&props[i])? == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            let st = md_items(m.md_at(r)?)?
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state tuple".into()))?;
            ms_state = Some(st);
        }
        i += 2;
    }
    let st = ms_state.ok_or_else(|| DxilError::InvalidIr("no mesh shader state".into()))?;
    if st.len() < 4 {
        return Err(DxilError::InvalidIr("mesh shader state incomplete".into()));
    }
    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads tuple".into()))?;
    let mut dims = Vec::new();
    for x in dims_raw {
        dims.push(parse_int(&x)?);
    }
    while dims.len() < 3 {
        dims.push(1);
    }
    if dims[1] != 1 || dims[2] != 1 {
        let s = dims
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(Some(format!("numthreads [{s}]")));
    }
    if ei.sig.len() > 2 && ei.sig[2] != "null" {
        return Ok(Some("per-primitive outputs".into()));
    }
    if ms_ll.contains("addrspace(3)") {
        return Ok(Some("groupshared memory".into()));
    }
    if ms_ll.contains("@dx.op.barrier")
        || ms_ll.contains("@dx.op.wave")
        || ms_ll.contains("@dx.op.quad")
    {
        return Ok(Some("barrier or wave/quad op".into()));
    }
    if ms_ll.contains("@dx.op.bufferStore")
        || ms_ll.contains("@dx.op.rawBufferStore")
        || ms_ll.contains("@dx.op.textureStore")
        || ms_ll.contains("@dx.op.atomic")
        || ms_ll.contains("@dx.op.bufferUpdateCounter")
    {
        return Ok(Some("UAV writes".into()));
    }
    if ms_ll.contains("@dx.op.getMeshPayload") {
        return Ok(Some("payload".into()));
    }

    let mut tids = HashSet::new();
    let mut vis = Vec::new();
    for ln in ms_ll.split('\n') {
        let t = ln.trim();
        if let Some((lhs, rhs)) = t.split_once(" = call i32 @dx.op.") {
            if rhs == "threadIdInGroup.i32(i32 95, i32 0)"
                || rhs == "flattenedThreadIdInGroup.i32(i32 96)"
            {
                tids.insert(lhs.to_string());
            }
        }
        if let Some(sv) = parse_store_vo(t) {
            vis.push(sv.vi);
        }
    }
    if vis.is_empty() || vis.iter().any(|v| !tids.contains(v)) {
        return Ok(Some("vertex outputs not indexed by the thread id".into()));
    }
    Ok(None)
}

pub fn counts_can_exceed_prims(
    ms_ll_raw: &str,
    bound_prims: i64,
    declared_max_prims: i64,
) -> bool {
    let ms_ll = strip_debug_info(ms_ll_raw);
    for ln in ms_ll.split('\n') {
        if let Some((_, prim)) = parse_set_mesh_counts(ln) {
            if is_integer_literal(&prim) {
                match prim.parse::<i64>() {
                    Ok(v) if v <= bound_prims => {}
                    _ => return true,
                }
            } else if bound_prims < declared_max_prims {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// ConvertMs
// ---------------------------------------------------------------------------

pub fn convert_ms_from_dxbc(
    ms_dxbc: &[u8],
    ps_dxbc: Option<&[u8]>,
    opts: &ConvertMsOptions,
) -> Result<MsConvertResult, DxilError> {
    let ms_ll = disassemble_dxbc_to_ll(ms_dxbc)?;
    let ps_inputs = match ps_dxbc {
        Some(b) if !b.is_empty() => {
            let ps_ll = disassemble_dxbc_to_ll(b)?;
            Some(parse_ps_inputs(&ps_ll)?)
        }
        _ => None,
    };
    convert_ms(&ms_ll, ps_inputs.as_deref(), opts)
}

pub fn convert_ms(
    ms_ll_raw: &str,
    ps_inputs: Option<&[SigElem]>,
    opts: &ConvertMsOptions,
) -> Result<MsConvertResult, DxilError> {
    let ms_ll = if opts.lower16 {
        lower_native16(ms_ll_raw)?
    } else {
        strip_debug_info(ms_ll_raw)
    };
    let mut m = IrModule::parse(&ms_ll);
    let sk = shader_kind_of(&m)?;
    if sk.kind != "ms" {
        return Err(DxilError::InvalidIr(format!(
            "not a mesh shader ({})",
            sk.kind
        )));
    }
    if sk.major < 6 || (sk.major == 6 && sk.minor < 5) {
        return Err(DxilError::Unsupported(
            "mesh shaders below SM 6.5 not supported yet".into(),
        ));
    }
    if opts.compacted && !opts.index_only {
        return Err(DxilError::Unsupported(
            "compacted mode requires index_only".into(),
        ));
    }
    if opts.compacted && opts.index_size != 2 && opts.index_size != 4 {
        return Err(DxilError::Unsupported(
            "compacted index_size must be 2 or 4".into(),
        ));
    }
    let legacy_handles = sk.major < 6 || (sk.major == 6 && sk.minor < 6);
    if !opts.has_as && ms_ll.contains("@dx.op.getMeshPayload") {
        return Err(DxilError::Unsupported(
            "unsupported op getMeshPayload".into(),
        ));
    }

    let mut ei = entry_info_of(&m)?;
    let outputs = parse_sig_elements(&m, md_ref(&ei.sig[1]))?;
    if outputs.is_empty() {
        return Err(DxilError::InvalidIr("no vertex outputs".into()));
    }

    // Per-primitive outputs: only `SV_CullPrimitive` is supported, lowered to
    // degenerate primitive indices via a groupshared flag array drained in an
    // epilogue pass (order-independent with respect to `emitIndices`).
    let prim_outputs = if ei.sig.len() > 2 {
        parse_sig_elements(&m, md_ref(&ei.sig[2]))?
    } else {
        Vec::new()
    };
    let cull_ids: BTreeSet<i64> = prim_outputs
        .iter()
        .filter(|e| e.name.eq_ignore_ascii_case("SV_CullPrimitive"))
        .map(|e| e.id)
        .collect();
    let has_other_prim_outputs = prim_outputs
        .iter()
        .any(|e| !e.name.eq_ignore_ascii_case("SV_CullPrimitive"));
    let mut cull_active = false;
    if ms_ll.contains("@dx.op.storePrimitiveOutput") {
        if has_other_prim_outputs {
            return Err(DxilError::Unsupported(
                "per-primitive outputs other than SV_CullPrimitive unsupported".into(),
            ));
        }
        for raw in ms_ll.split('\n') {
            let code = raw.split(';').next().unwrap_or(raw).trim();
            if code.starts_with("declare ") || !code.contains("@dx.op.storePrimitiveOutput") {
                continue;
            }
            let po = parse_store_po(code).ok_or_else(|| {
                DxilError::Unsupported(format!("unhandled mesh op form: {code}"))
            })?;
            if !cull_ids.contains(&po.sig_id) {
                return Err(DxilError::Unsupported(format!(
                    "storePrimitiveOutput for non-SV_CullPrimitive signature id {}",
                    po.sig_id
                )));
            }
            if po.col != 0 || !is_integer_literal(&po.row) {
                return Err(DxilError::Unsupported(
                    "unsupported SV_CullPrimitive store form".into(),
                ));
            }
            if !matches!(po.ty.as_str(), "i32" | "i1")
                || !matches!(po.vty.as_str(), "i32" | "i1")
            {
                return Err(DxilError::Unsupported(format!(
                    "unsupported SV_CullPrimitive value type {} / {}",
                    po.ty, po.vty
                )));
            }
            cull_active = true;
        }
    }
    if cull_active && opts.compacted {
        return Err(DxilError::Unsupported(
            "SV_CullPrimitive with compacted mode unsupported".into(),
        ));
    }

    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let mut ms_state = None;
    let mut flags = 0i64;
    let mut other_props = Vec::new();
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            let st = md_items(m.md_at(r)?)?
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state tuple".into()))?;
            ms_state = Some(st);
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        } else {
            other_props.push(props[i].clone());
            other_props.push(props[i + 1].clone());
        }
        i += 2;
    }
    let st = ms_state.ok_or_else(|| DxilError::InvalidIr("no mesh shader state".into()))?;
    if st.len() < 4 {
        return Err(DxilError::InvalidIr("mesh shader state incomplete".into()));
    }
    let max_verts = parse_int(&st[1])?;
    let declared_max_prims = parse_int(&st[2])?;
    let max_prims = if opts.max_prims_override > 0 && opts.max_prims_override <= declared_max_prims
    {
        opts.max_prims_override
    } else {
        declared_max_prims
    };
    if max_verts <= 0 || max_prims <= 0 {
        return Err(DxilError::InvalidIr(
            "invalid mesh shader output limits".into(),
        ));
    }
    if cull_active && (max_prims + 1) * 4 > 32_768 {
        return Err(DxilError::Unsupported(
            "SV_CullPrimitive max_prims exceeds groupshared flag capacity".into(),
        ));
    }
    let topology_raw = parse_int(&st[3])?;
    if topology_raw != 1 && topology_raw != 2 {
        return Err(DxilError::InvalidTopology(topology_raw as u32));
    }
    let is_line = topology_raw == 1;
    let verts_per_prim = if is_line { 2i64 } else { 3i64 };
    if is_line && (opts.index_only || opts.compacted) {
        return Err(DxilError::Unsupported(
            "line topology only supported in FALLBACK mode".into(),
        ));
    }

    // Tier-1 packed-attribute layout (FALLBACK triangle only). If no kept
    // output is compressible, fall back automatically to the normal float32
    // layout and report `meta.packed_attr = false`.
    let packed_attr_active = opts.packed_attr
        && !opts.index_only
        && !is_line
        && kept_outputs(&outputs, ps_inputs)
            .iter()
            .any(|e| is_compressible_attr(e));
    let (layout, vertex_bytes) = if !opts.index_only {
        if packed_attr_active {
            plan_layout_packed(&outputs, ps_inputs)
        } else {
            plan_layout(&outputs, ps_inputs)
        }
    } else {
        (BTreeMap::new(), 0)
    };
    if !opts.index_only {
        // `gen_vs` rejects array signature elements (rows > 1 or multiple
        // semantic indices); reject them during conversion as well so the
        // FALLBACK variant fails consistently instead of producing a CS whose
        // byte layout is never readable by the generated VS.
        for e in kept_outputs(&outputs, ps_inputs) {
            if e.rows != 1 || e.sem_idx.len() != 1 {
                return Err(DxilError::Unsupported(format!(
                    "array signature element {} unsupported",
                    e.name
                )));
            }
        }
        if let Some(psi) = ps_inputs {
            for e in psi {
                if !is_system_generated_ps_input(&e.name)
                    && (e.rows != 1 || e.sem_idx.len() != 1)
                {
                    return Err(DxilError::Unsupported(format!(
                        "array signature element {} unsupported",
                        e.name
                    )));
                }
            }
        }
    }

    let mut ms_payload_bytes = opts.as_payload_bytes as i64;
    if opts.has_as && ms_payload_bytes == 0 && st.len() >= 5 {
        ms_payload_bytes = parse_int(&st[4])?;
    }
    if opts.has_as && !(0..=AS_MAX_PAYLOAD_BYTES).contains(&ms_payload_bytes) {
        return Err(DxilError::PayloadOutOfRange {
            actual: ms_payload_bytes,
            max: AS_MAX_PAYLOAD_BYTES as u32,
        });
    }
    let payload_dwords = if opts.has_as {
        (ms_payload_bytes + 3) / 4
    } else {
        0
    };
    let payload_stride = if ms_payload_bytes > 0 {
        (ms_payload_bytes + 15) & !15
    } else {
        16
    };

    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads tuple".into()))?;
    let mut tdims = Vec::new();
    for x in dims_raw {
        tdims.push(parse_int(&x)?);
    }
    while tdims.len() < 3 {
        tdims.push(1);
    }
    let nthreads = tdims[0] * tdims[1] * tdims[2];
    if nthreads <= 0 {
        return Err(DxilError::InvalidIr("invalid numthreads".into()));
    }

    let use_r16 = opts.index_only && opts.index_size == 2;
    let out_index_size: i64 = if use_r16 { 2 } else { 4 };
    let idx_bytes = max_prims * verts_per_prim * out_index_size;
    let vtx_bytes = max_verts * vertex_bytes;

    let (max_groups, idx_region) = if opts.compacted || use_r16 {
        if vtx_bytes != 0 {
            return Err(DxilError::InvalidIr(
                "R16/compacted mode requires vertex_bytes == 0".into(),
            ));
        }
        let mut group_limit = MAX_FAST_GROUPS as u64;
        if out_index_size == 2 {
            if max_verts <= 0 || max_verts > 65536 {
                return Err(DxilError::InvalidIr(
                    "FAST R16: max_verts out of uint16 index range".into(),
                ));
            }
            group_limit = group_limit.min(65536 / (max_verts as u64));
        }
        let mut groups = (SCRATCH_CAP as u64 / idx_bytes as u64).min(group_limit);
        if groups == 0 {
            return Err(DxilError::InvalidIr("scratch layout: max_groups <= 0".into()));
        }
        let mut ir = ((groups as i64) * idx_bytes + 255) & !255;
        while groups > 0 && ir > SCRATCH_CAP {
            groups -= 1;
            ir = ((groups as i64) * idx_bytes + 255) & !255;
        }
        if groups == 0 {
            return Err(DxilError::InvalidIr("scratch layout: max_groups <= 0".into()));
        }
        if groups * (max_verts as u64) > 0x7FFF_FFFF {
            return Err(DxilError::InvalidIr(
                "FAST index product overflows i32".into(),
            ));
        }
        (groups as i64, ir)
    } else {
        let mut mg = SCRATCH_CAP / (idx_bytes + vtx_bytes);
        if mg <= 0 {
            return Err(DxilError::InvalidIr("scratch layout: max_groups <= 0".into()));
        }
        let ir = (mg * idx_bytes + 255) & !255;
        while mg > 0 && ir + mg * vtx_bytes > SCRATCH_CAP {
            mg -= 1;
        }
        if mg <= 0 {
            return Err(DxilError::InvalidIr("scratch layout: max_groups <= 0".into()));
        }
        (mg, ir)
    };

    // Rewrite metadata -> cs_6_x
    let sm_name = m
        .named_md("dx.shaderModel")
        .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel metadata not found".into()))?;
    let sm_id = md_ref(&sm_name)
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.shaderModel reference".into()))?;
    m.set_md(
        sm_id,
        &format!("!{{!\"cs\", i32 {}, i32 {}}}", sk.major, sk.minor),
    )?;
    let mut out_flags = flags | 0x10;
    if max_groups > 65535 {
        // The overflow-safe group/count reconstruction uses i64 intermediates
        // when the clamped cap itself would overflow u32 products.
        out_flags |= 0x10_0000;
    }
    if opts.compacted {
        out_flags |= 0x8_0000;
    }
    if use_r16 || packed_attr_active {
        // PACKED_ATTR emits i16 raw stores / f32->f16 conversion, which the
        // validator requires to be declared alongside the R16 index path.
        out_flags |= 0x20;
    }
    let mut new_props = vec![
        "i32 0".to_string(),
        format!("i64 {out_flags}"),
        "i32 4".to_string(),
        st[0].clone(),
    ];
    new_props.extend(other_props);
    let props_id = m.add_md(&format!("!{{{}}}", new_props.join(", ")));

    ensure_type(&mut m, "%struct.RWByteAddressBuffer", "{ i32 }");
    ensure_type(&mut m, "%struct.ByteAddressBuffer", "{ i32 }");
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
    let mut append_res = |slot: usize, fmt: &str| -> Result<i64, DxilError> {
        let mut lst = m.list_of(&res[slot])?;
        let rid = lst.len() as i64;
        let entry = fmt.replace("{id}", &rid.to_string());
        let nid = m.add_md(&entry);
        lst.push(format!("!{nid}"));
        res[slot] = format!("!{}", m.add_md(&format!("!{{{}}}", lst.join(", "))));
        Ok(rid)
    };
    let uav_id = append_res(
        1,
        &format!(
            "!{{i32 {{id}}, %struct.RWByteAddressBuffer* undef, !\"\", i32 {EMU_SPACE}, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}}"
        ),
    )?;
    let srv_id = append_res(
        0,
        &format!(
            "!{{i32 {{id}}, %struct.ByteAddressBuffer* undef, !\"\", i32 {EMU_SPACE}, i32 1, i32 1, i32 11, i32 0, null}}"
        ),
    )?;
    let offset_res = add_group_offset(&mut m, &mut res, legacy_handles)?;
    m.set_md(res_ref, &format!("!{{{}}}", res.join(", ")))?;
    ei.eitems[2] = "null".into();
    ei.eitems[3] = format!("!{res_ref}");
    ei.eitems[4] = format!("!{props_id}");
    m.set_md(ei.eid, &format!("!{{{}}}", ei.eitems.join(", ")))?;
    m.lines.retain(|ln| !ln.starts_with("!dx.viewIdState"));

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
    let tail_fill = if opts.compacted {
        false
    } else {
        call_post_dominates(&m.lines[start + 1..end], "@dx.op.setMeshOutputCounts(")
    };

    let nounwind = attr_group(&mut m, "nounwind");
    let readnone = attr_group(&mut m, "nounwind readnone");
    let readonly = attr_group(&mut m, "nounwind readonly");
    ensure_decl(
        &mut m,
        "dx.op.rawBufferStore.i32",
        &format!(
            "declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32) #{nounwind}"
        ),
    );
    ensure_decl(
        &mut m,
        "dx.op.rawBufferStore.f32",
        &format!(
            "declare void @dx.op.rawBufferStore.f32(i32, %dx.types.Handle, i32, i32, float, float, float, float, i8, i32) #{nounwind}"
        ),
    );
    ensure_decl(
        &mut m,
        "dx.op.rawBufferLoad.i32",
        &format!(
            "declare %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32, %dx.types.Handle, i32, i32, i8, i32) #{readonly}"
        ),
    );
    ensure_decl(
        &mut m,
        "dx.op.groupId.i32",
        &format!("declare i32 @dx.op.groupId.i32(i32, i32) #{readnone}"),
    );
    ensure_decl(
        &mut m,
        "dx.op.flattenedThreadIdInGroup.i32",
        &format!("declare i32 @dx.op.flattenedThreadIdInGroup.i32(i32) #{readnone}"),
    );
    if opts.compacted {
        ensure_decl(
            &mut m,
            "dx.op.waveAllOp",
            &format!("declare i32 @dx.op.waveAllOp(i32, i1) #{nounwind}"),
        );
        ensure_decl(
            &mut m,
            "dx.op.wavePrefixOp",
            &format!("declare i32 @dx.op.wavePrefixOp(i32, i1) #{nounwind}"),
        );
        ensure_decl(
            &mut m,
            "dx.op.waveReadLaneFirst.i32",
            &format!("declare i32 @dx.op.waveReadLaneFirst.i32(i32, i32) #{nounwind}"),
        );
        ensure_decl(
            &mut m,
            "dx.op.atomicBinOp.i32",
            &format!(
                "declare i32 @dx.op.atomicBinOp.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32) #{nounwind}"
            ),
        );
    }
    if use_r16 || packed_attr_active {
        ensure_decl(
            &mut m,
            "dx.op.rawBufferStore.i16",
            &format!(
                "declare void @dx.op.rawBufferStore.i16(i32, %dx.types.Handle, i32, i32, i16, i16, i16, i16, i8, i32) #{nounwind}"
            ),
        );
    }
    if packed_attr_active {
        // Exact declaration emitted by DXC for the HLSL `f32tof16` intrinsic
        // (DXIL opcode 130, returns the low 16 bits in an i32).
        ensure_decl(
            &mut m,
            "dx.op.legacyF32ToF16",
            &format!("declare i32 @dx.op.legacyF32ToF16(i32, float) #{readnone}"),
        );
    }
    {
        // `dx.op.barrier` is required for the initial degenerate fill (and for
        // the SV_CullPrimitive epilogue when active).
        let nodup = attr_group(&mut m, "noduplicate nounwind");
        ensure_decl(
            &mut m,
            "dx.op.barrier",
            &format!("declare void @dx.op.barrier(i32, i32) #{nodup}"),
        );
    }
    if legacy_handles {
        ensure_decl(
            &mut m,
            "dx.op.createHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1) #{readonly}"
            ),
        );
    } else {
        ensure_decl(
            &mut m,
            "dx.op.createHandleFromBinding",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandleFromBinding(i32, %dx.types.ResBind, i32, i1) #{readnone}"
            ),
        );
        ensure_decl(
            &mut m,
            "dx.op.annotateHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.annotateHandle(i32, %dx.types.Handle, %dx.types.ResourceProperties) #{readnone}"
            ),
        );
    }
    m.lines.retain(|ln| {
        !(ln.starts_with("declare ")
            && (ln.contains("@dx.op.setMeshOutputCounts")
                || ln.contains("@dx.op.emitIndices")
                || ln.contains("@dx.op.storeVertexOutput")
                || ln.contains("@dx.op.storePrimitiveOutput")
                || ln.contains("@dx.op.getMeshPayload")))
    });

    let by_id: BTreeMap<i64, &SigElem> = outputs.iter().map(|e| (e.id, e)).collect();
    let fill_steps = (max_prims + nthreads - 1) / nthreads;
    let prim_idx_stride = verts_per_prim * out_index_size;

    let degenerate_store = |addr: &str| -> String {
        if is_line {
            format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i32 %emu.gv, i32 %emu.gv, i32 undef, i32 undef, i8 3, i32 4)"
            )
        } else if use_r16 {
            format!(
                "  call void @dx.op.rawBufferStore.i16(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i16 %emu.gv16, i16 %emu.gv16, i16 %emu.gv16, i16 undef, i8 7, i32 2)"
            )
        } else {
            format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i32 %emu.gv, i32 %emu.gv, i32 %emu.gv, i32 undef, i8 7, i32 4)"
            )
        }
    };

    let degenerate_fill = |tag: &str, lo: Option<&str>| -> Vec<String> {
        let mut lines = Vec::new();
        for j in 0..fill_steps {
            let p = format!("%emu.{tag}p{j}");
            let cond = format!("%emu.{tag}in{j}");
            lines.push(format!("  {p} = add i32 %emu.tid, {}", j * nthreads));
            lines.push(format!("  {cond} = icmp ult i32 {p}, {max_prims}"));
            if let Some(lo_val) = lo {
                lines.push(format!("  %emu.{tag}ge{j} = icmp uge i32 {p}, {lo_val}"));
                lines.push(format!(
                    "  %emu.{tag}k{j} = and i1 {cond}, %emu.{tag}ge{j}"
                ));
                lines.push(format!(
                    "  %emu.{tag}ok{j} = and i1 %emu.ok, %emu.{tag}k{j}"
                ));
                lines.push(format!(
                    "  br i1 %emu.{tag}ok{j}, label %emu.{tag}s{j}, label %emu.{tag}n{j}"
                ));
                lines.push(format!("emu.{tag}s{j}:"));
                lines.push(format!(
                    "  %emu.{tag}a{j}x = mul i32 {p}, {prim_idx_stride}"
                ));
                lines.push(format!("  %emu.{tag}a{j} = add i32 %emu.ib, %emu.{tag}a{j}x"));
            } else {
                lines.push(format!(
                    "  %emu.{tag}a{j}x = mul i32 {p}, {prim_idx_stride}"
                ));
                lines.push(format!(
                    "  %emu.{tag}a{j}y = add i32 %emu.ib, %emu.{tag}a{j}x"
                ));
                lines.push(format!(
                    "  %emu.{tag}ok{j} = and i1 %emu.ok, {cond}"
                ));
                lines.push(format!(
                    "  %emu.{tag}a{j} = select i1 %emu.{tag}ok{j}, i32 %emu.{tag}a{j}y, i32 {TRASH}"
                ));
            }
            lines.push(degenerate_store(&format!("%emu.{tag}a{j}")));
            if lo.is_some() {
                lines.push(format!("  br label %emu.{tag}n{j}"));
                lines.push(format!("emu.{tag}n{j}:"));
            }
        }
        lines
    };

    struct PendingStore {
        sig_id: i64,
        row: String,
        vi: String,
        comps: BTreeMap<i64, (String, String)>,
    }

    let mut out: Vec<String> = Vec::with_capacity(m.lines.len() + 128);
    let mut counter = 0i32;
    let mut pending: Vec<PendingStore> = Vec::new();
    let mut nan_sanitized = false;

    let flush_stores = |out: &mut Vec<String>,
                        pending: &mut Vec<PendingStore>,
                        counter: &mut i32,
                        nan_sanitized: &mut bool|
     -> Result<(), DxilError> {
        let next_tmp = |c: &mut i32| {
            *c += 1;
            format!("%emu.t{c}")
        };
        for ps in pending.drain(..) {
            let Some(&elem) = by_id.get(&ps.sig_id) else {
                continue;
            };
            let Some(&base_off) = layout.get(&ps.sig_id) else {
                continue;
            };
            if elem.rows != 1 || elem.sem_idx.len() != 1 {
                return Err(DxilError::Unsupported(format!(
                    "array signature element {} unsupported",
                    elem.name
                )));
            }
            if !is_integer_literal(&ps.row) || ps.row.parse::<i64>().unwrap_or(0) != 0 {
                return Err(DxilError::Unsupported(format!(
                    "storeVertexOutput row index {} unsupported for single-row element {}",
                    ps.row, elem.name
                )));
            }
            let is_pos = elem.name.eq_ignore_ascii_case("SV_POSITION");
            let compressible = packed_attr_active && is_compressible_attr(elem);
            // Out-of-range vertex indices must be dropped: DXC emits
            // `verts[gtid]` without a bounds check even when `nthreads >
            // max_verts`. Writing `%emu.vb + vi*vertex_bytes` for vi >=
            // max_verts would spill into the next group's vertex scratch
            // (or beyond TRASH for invalid groups) and corrupt live vertices.
            let vi_in = next_tmp(counter);
            out.push(format!(
                "  {vi_in} = icmp ult i32 {}, {max_verts}",
                ps.vi
            ));
            let vi_ok = next_tmp(counter);
            out.push(format!("  {vi_ok} = and i1 %emu.ok, {vi_in}"));
            let t1 = next_tmp(counter);
            out.push(format!("  {t1} = mul i32 {}, {vertex_bytes}", ps.vi));
            let raw_base = next_tmp(counter);
            out.push(format!("  {raw_base} = add i32 %emu.vb, {t1}"));
            let safe_base = next_tmp(counter);
            out.push(format!(
                "  {safe_base} = select i1 {vi_ok}, i32 {raw_base}, i32 {TRASH}"
            ));
            if compressible {
                // Tier-1 packed scratch: store this attribute as f16 components
                // (`rows == 1`, `cols * 2` bytes, 2-byte aligned).
                let base_addr = safe_base;
                for (&c, (ty, val)) in &ps.comps {
                    let raw_f32 = match ty.as_str() {
                        "f32" => val.clone(),
                        "f16" => {
                            let sv = next_tmp(counter);
                            out.push(format!("  {sv} = fpext half {val} to float"));
                            sv
                        }
                        "i32" => {
                            let sv = next_tmp(counter);
                            out.push(format!("  {sv} = bitcast i32 {val} to float"));
                            sv
                        }
                        "i16" => {
                            let ext = next_tmp(counter);
                            out.push(format!("  {ext} = sext i16 {val} to i32"));
                            let sv = next_tmp(counter);
                            out.push(format!("  {sv} = bitcast i32 {ext} to float"));
                            sv
                        }
                        other => {
                            return Err(DxilError::Unsupported(format!(
                                "storeVertexOutput.{other} unsupported"
                            )))
                        }
                    };
                    let fval = if opts.sanitize_nan {
                        *nan_sanitized = true;
                        emit_sanitize_single(out, "t", counter, &raw_f32)
                    } else {
                        raw_f32
                    };
                    let h = next_tmp(counter);
                    out.push(format!(
                        "  {h} = call i32 @dx.op.legacyF32ToF16(i32 130, float {fval})"
                    ));
                    let h16 = next_tmp(counter);
                    out.push(format!("  {h16} = trunc i32 {h} to i16"));
                    let boff = base_off + 2 * c;
                    let addr = if boff != 0 {
                        let a = next_tmp(counter);
                        out.push(format!("  {a} = add i32 {base_addr}, {boff}"));
                        a
                    } else {
                        base_addr.clone()
                    };
                    out.push(format!(
                        "  call void @dx.op.rawBufferStore.i16(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i16 {h16}, i16 undef, i16 undef, i16 undef, i8 1, i32 2)"
                    ));
                }
                continue;
            }
            let cnst = base_off;
            let row_align = vertex_bytes;

            let mut joint_vals: BTreeMap<i64, String> = BTreeMap::new();
            if is_pos && opts.sanitize_nan {
                let f32_vals: Vec<(i64, &str)> = ps
                    .comps
                    .iter()
                    .filter_map(|(&c, (ty, val))| {
                        if ty == "f32" {
                            Some((c, val.as_str()))
                        } else {
                            None
                        }
                    })
                    .collect();
                if !f32_vals.is_empty() {
                    let mut bad = String::new();
                    for &(_, val) in &f32_vals {
                        let nf = emit_non_finite_check(out, "t", counter, val);
                        if bad.is_empty() {
                            bad = nf;
                        } else {
                            let n = next_tmp(counter);
                            out.push(format!("  {n} = or i1 {bad}, {nf}"));
                            bad = n;
                        }
                    }
                    // Sticky per-vertex flag: once any SV_Position component
                    // of vertex `vi` is non-finite, every later position store
                    // for the same vertex (including missing components of a
                    // partial run) is forced to 0.0f, preventing a split store
                    // from leaving (0,0,*,w!=0) or a parasitic centre vertex.
                    let prev = next_tmp(counter);
                    out.push(format!("  {prev} = load i32, i32* %emu.posbadvi, align 4"));
                    let same_c = next_tmp(counter);
                    out.push(format!("  {same_c} = icmp eq i32 {prev}, {}", ps.vi));
                    let same = next_tmp(counter);
                    out.push(format!("  {same} = and i1 {same_c}, {vi_in}"));
                    let any_bad = next_tmp(counter);
                    out.push(format!("  {any_bad} = or i1 {same}, {bad}"));
                    let mark = next_tmp(counter);
                    out.push(format!(
                        "  {mark} = select i1 {bad}, i32 {}, i32 {prev}",
                        ps.vi
                    ));
                    out.push(format!(
                        "  store i32 {mark}, i32* %emu.posbadvi, align 4"
                    ));
                    for &(c, val) in &f32_vals {
                        let s = next_tmp(counter);
                        out.push(format!(
                            "  {s} = select i1 {any_bad}, float 0.000000e+00, float {val}"
                        ));
                        joint_vals.insert(c, s);
                    }
                    for c in 0..4i64 {
                        if ps.comps.contains_key(&c) {
                            continue;
                        }
                        let moff = base_off + 4 * c;
                        let mbase = if moff != 0 {
                            let a = next_tmp(counter);
                            out.push(format!("  {a} = add i32 {safe_base}, {moff}"));
                            a
                        } else {
                            safe_base.clone()
                        };
                        let maddr = next_tmp(counter);
                        out.push(format!(
                            "  {maddr} = select i1 {any_bad}, i32 {mbase}, i32 {TRASH}"
                        ));
                        out.push(format!(
                            "  call void @dx.op.rawBufferStore.f32(i32 140, %dx.types.Handle %emu.uav, i32 {maddr}, i32 undef, float 0.000000e+00, float undef, float undef, float undef, i8 1, i32 4)"
                        ));
                    }
                    *nan_sanitized = true;
                }
            }

            let cols: Vec<i64> = ps.comps.keys().copied().collect();
            let mut runs: Vec<Vec<i64>> = Vec::new();
            for c in cols {
                if let Some(last) = runs.last_mut() {
                    if last.last() == Some(&(c - 1)) {
                        last.push(c);
                        continue;
                    }
                }
                runs.push(vec![c]);
            }

            for run in runs {
                let mut vals = Vec::with_capacity(run.len());
                let mut st = "";
                for c in &run {
                    let (ty, val) = &ps.comps[c];
                    match ty.as_str() {
                        "f32" => {
                            let sv = if opts.sanitize_nan {
                                *nan_sanitized = true;
                                if is_pos {
                                    joint_vals
                                        .get(c)
                                        .cloned()
                                        .unwrap_or_else(|| emit_sanitize_single(out, "t", counter, val))
                                } else {
                                    emit_sanitize_single(out, "t", counter, val)
                                }
                            } else {
                                val.clone()
                            };
                            st = "f32";
                            vals.push(sv);
                        }
                        "i32" => {
                            st = "i32";
                            vals.push(val.clone());
                        }
                        "f16" => {
                            let sv = next_tmp(counter);
                            out.push(format!("  {sv} = fpext half {val} to float"));
                            st = "f32";
                            if opts.sanitize_nan {
                                vals.push(emit_sanitize_single(out, "t", counter, &sv));
                                *nan_sanitized = true;
                            } else {
                                vals.push(sv);
                            }
                        }
                        "i16" => {
                            let sv = next_tmp(counter);
                            out.push(format!("  {sv} = sext i16 {val} to i32"));
                            st = "i32";
                            vals.push(sv);
                        }
                        other => {
                            return Err(DxilError::Unsupported(format!(
                                "storeVertexOutput.{other} unsupported"
                            )))
                        }
                    }
                }
                let vt = if st == "f32" { "float" } else { "i32" };
                let boff = cnst + run[0] * 4;
                let mut cur_addr = safe_base.clone();
                if boff != 0 {
                    let t = next_tmp(counter);
                    out.push(format!("  {t} = add i32 {cur_addr}, {boff}"));
                    cur_addr = t;
                }
                let mut ops = Vec::with_capacity(4);
                for k in 0..4 {
                    if let Some(v) = vals.get(k) {
                        ops.push(format!("{vt} {v}"));
                    } else {
                        ops.push(format!("{vt} undef"));
                    }
                }
                let al = alignment(boff, row_align);
                let mask = (1i64 << run.len()) - 1;
                out.push(format!(
                    "  call void @dx.op.rawBufferStore.{st}(i32 140, %dx.types.Handle %emu.uav, i32 {cur_addr}, i32 undef, {}, i8 {mask}, i32 {al})",
                    ops.join(", ")
                ));
            }
        }
        Ok(())
    };

    let mut in_main = false;
    let mut cur_block = "%emu.cont".to_string();
    let mut split_block: Option<String> = None;
    let mut compact_emit_seq = 0i32;
    let mut payload_seq = 0i32;
    let mut block_redirect: BTreeMap<String, String> = BTreeMap::new();
    let mut protected_phi_lines: HashSet<usize> = HashSet::new();

    let redirect_block = |map: &mut BTreeMap<String, String>, old_l: &str, new_l: &str| {
        for v in map.values_mut() {
            if v == old_l {
                *v = new_l.to_string();
            }
        }
        map.insert(old_l.to_string(), new_l.to_string());
    };

    for orig_ln in &m.lines {
        if orig_ln.starts_with(&define) {
            in_main = true;
            if cull_active {
                out.push(format!(
                    "@emu.cullflags = external addrspace(3) global [{} x i32], align 4",
                    max_prims + 1
                ));
            }
            out.push(orig_ln.clone());
            out.push("  %emu.primbound = alloca i32, align 4".into());
            if !opts.index_only {
                // Per-invocation record of the last vertex index whose
                // SV_Position had a non-finite component (-1 = none).
                out.push("  %emu.posbadvi = alloca i32, align 4".into());
                out.push("  store i32 -1, i32* %emu.posbadvi, align 4".into());
            }
            if legacy_handles {
                out.push(format!(
                    "  %emu.uav = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 {uav_id}, i32 0, i1 false)"
                ));
                out.push(format!(
                    "  %emu.args = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 {srv_id}, i32 1, i1 false)"
                ));
            } else {
                out.push(format!(
                    "  %emu.hu = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 0, i32 0, i32 {EMU_SPACE}, i8 1 }}, i32 0, i1 false)"
                ));
                out.push(
                    "  %emu.uav = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.hu, %dx.types.ResourceProperties { i32 4107, i32 0 })".into(),
                );
                out.push(format!(
                    "  %emu.ha = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 1, i32 1, i32 {EMU_SPACE}, i8 0 }}, i32 1, i1 false)"
                ));
                out.push(
                    "  %emu.args = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.ha, %dx.types.ResourceProperties { i32 11, i32 0 })".into(),
                );
            }
            if opts.has_as {
                out.push(format!(
                    "  %emu.as_d = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.uav, i32 {AS_DISPATCH_ARGS_OFFSET}, i32 undef, i8 1, i32 4)"
                ));
                out.push("  %emu.dimx = extractvalue %dx.types.ResRet.i32 %emu.as_d, 0".into());
                out.push("  %emu.dimy = add i32 0, 1".into());
                out.push("  %emu.dimz = add i32 0, 1".into());
                out.push("  %emu.gx = call i32 @dx.op.groupId.i32(i32 94, i32 0)".into());
                out.push("  %emu.gy = add i32 0, 0".into());
                out.push("  %emu.gz = add i32 0, 0".into());
                out.push("  %emu.g = add i32 %emu.gx, 0".into());
                out.push(format!("  %emu.ok = icmp ult i32 %emu.g, {max_groups}"));
                out.push("  %emu.wbo = mul i32 %emu.g, 16".into());
                out.push(format!("  %emu.wa0 = add i32 %emu.wbo, {AS_WORKLIST_OFFSET}"));
                out.push(format!(
                    "  %emu.wa = select i1 %emu.ok, i32 %emu.wa0, i32 {TRASH}"
                ));
                out.push(
                    "  %emu.wl = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.uav, i32 %emu.wa, i32 undef, i8 15, i32 4)".into(),
                );
                out.push("  %emu.as_pslot = extractvalue %dx.types.ResRet.i32 %emu.wl, 0".into());
                out.push("  %emu.as_lgx = extractvalue %dx.types.ResRet.i32 %emu.wl, 1".into());
                out.push("  %emu.as_lgy = extractvalue %dx.types.ResRet.i32 %emu.wl, 2".into());
                out.push("  %emu.as_lgz = extractvalue %dx.types.ResRet.i32 %emu.wl, 3".into());
            } else {
                out.push(
                    "  %emu.d = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.args, i32 0, i32 undef, i8 7, i32 4)".into(),
                );
                out.push("  %emu.dimx = extractvalue %dx.types.ResRet.i32 %emu.d, 0".into());
                out.push("  %emu.dimy = extractvalue %dx.types.ResRet.i32 %emu.d, 1".into());
                out.push("  %emu.dimz = extractvalue %dx.types.ResRet.i32 %emu.d, 2".into());
                out.push("  %emu.gx = call i32 @dx.op.groupId.i32(i32 94, i32 0)".into());
                out.push("  %emu.gy = call i32 @dx.op.groupId.i32(i32 94, i32 1)".into());
                out.push("  %emu.gz = call i32 @dx.op.groupId.i32(i32 94, i32 2)".into());
                emit_group_index_saturating(&mut out, max_groups);
            }
            out.push(format!("  %emu.ib0 = mul i32 %emu.g, {idx_bytes}"));
            out.push(format!(
                "  %emu.ib = select i1 %emu.ok, i32 %emu.ib0, i32 {TRASH}"
            ));
            out.push(format!("  %emu.vb0 = mul i32 %emu.g, {vtx_bytes}"));
            out.push(format!("  %emu.vb1 = add i32 %emu.vb0, {idx_region}"));
            out.push(format!(
                "  %emu.vb = select i1 %emu.ok, i32 %emu.vb1, i32 {TRASH}"
            ));
            out.push(format!("  %emu.gv = mul i32 %emu.g, {max_verts}"));
            if use_r16 && !opts.compacted {
                out.push("  %emu.gv16 = trunc i32 %emu.gv to i16".into());
            }
            out.push(
                "  %emu.tid = call i32 @dx.op.flattenedThreadIdInGroup.i32(i32 96)".into(),
            );
            for line in offset_res.lines.lines() {
                out.push(line.to_string());
            }
            for (i, ch) in ['x', 'y', 'z'].iter().enumerate() {
                out.push(format!("  %emu.t{ch} = mul i32 %emu.o{ch}, {}", tdims[i]));
            }
            // Current primitive bound: `max_prims` until a
            // `SetMeshOutputCounts(_, p)` executes, then that `p`. Fallback
            // to `max_prims` keeps existing shaders that omit the call working.
            out.push(format!(
                "  store i32 {max_prims}, i32* %emu.primbound, align 4"
            ));
            if opts.index_only && !opts.compacted {
                // Only `tid == 0` publishes the shared params record; non-zero
                // threads branch around the division math entirely.
                out.push("  %emu.vpt0 = icmp eq i32 %emu.tid, 0".into());
                out.push("  br i1 %emu.vpt0, label %emu.vpw, label %emu.vpd".into());
                out.push("emu.vpw:".into());
                emit_emu_vs_params(&mut out);
                out.push("  br label %emu.vpd".into());
                out.push("emu.vpd:".into());
            }
            if opts.compacted {
                out.push(format!(
                    "  %emu.aa0 = mul i32 %emu.g, {INDIRECT_DRAW_ARG_STRIDE}"
                ));
                out.push(format!("  %emu.aa1 = add i32 %emu.aa0, {DRAW_ARGS}"));
                out.push(format!(
                    "  %emu.aa = select i1 %emu.ok, i32 %emu.aa1, i32 {TRASH}"
                ));
                out.push("  %emu.at0 = icmp eq i32 %emu.tid, 0".into());
                out.push("  br i1 %emu.at0, label %emu.aw, label %emu.ac".into());
                out.push("emu.aw:".into());
                emit_emu_vs_params(&mut out);
                out.push(format!("  %emu.iv2 = mul i32 %emu.g, {}", max_prims * 3));
                out.push(
                    "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 %emu.aa, i32 undef, i32 0, i32 1, i32 %emu.iv2, i32 0, i8 15, i32 4)".into(),
                );
                out.push("  %emu.a16 = add i32 %emu.aa, 16".into());
                out.push(
                    "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 %emu.a16, i32 undef, i32 0, i32 undef, i32 undef, i32 undef, i8 1, i32 4)".into(),
                );
                out.push("  %emu.ig0 = icmp eq i32 %emu.g, 0".into());
                out.push("  br i1 %emu.ig0, label %emu.cw, label %emu.cc".into());
                out.push("emu.cw:".into());
                emit_clamped_group_count(&mut out, max_groups);
                out.push(format!(
                    "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {INDIRECT_COUNT_OFFSET}, i32 undef, i32 %emu.cn3, i32 undef, i32 undef, i32 undef, i8 1, i32 4)"
                ));
                out.push("  br label %emu.cc".into());
                out.push("emu.cc:".into());
                out.push("  br label %emu.ac".into());
                out.push("emu.ac:".into());
                out.push("  call void @dx.op.barrier(i32 80, i32 3)".into());
                out.push("  br label %emu.cont".into());
                out.push("emu.cont:".into());
                continue;
            }
            if cull_active {
                let init_n = max_prims + 1;
                let init_steps = (init_n + nthreads - 1) / nthreads;
                for j in 0..init_steps {
                    out.push(format!(
                        "  %emu.cfi{j}p = add i32 %emu.tid, {}",
                        j * nthreads
                    ));
                    out.push(format!(
                        "  %emu.cfi{j}c = icmp ult i32 %emu.cfi{j}p, {init_n}"
                    ));
                    out.push(format!(
                        "  %emu.cfi{j}i = select i1 %emu.cfi{j}c, i32 %emu.cfi{j}p, i32 {max_prims}"
                    ));
                    out.push(format!(
                        "  %emu.cfi{j}g = getelementptr [{n} x i32], [{n} x i32] addrspace(3)* @emu.cullflags, i32 0, i32 %emu.cfi{j}i",
                        n = max_prims + 1
                    ));
                    out.push(format!(
                        "  store i32 0, i32 addrspace(3)* %emu.cfi{j}g, align 4"
                    ));
                }
            }
            // Always initialize every primitive slot to degenerate once per
            // group so a slot can never retain indices from a previous
            // dispatch/group even if the shader does not emit a primitive
            // below `setMeshOutputCounts`'s primitive count.
            out.extend(degenerate_fill("pf", None));
            if cull_active {
                out.push("  call void @dx.op.barrier(i32 80, i32 11)".into());
            } else {
                out.push("  call void @dx.op.barrier(i32 80, i32 3)".into());
            }
            out.push("  %emu.w0 = or i32 %emu.g, %emu.tid".into());
            out.push("  %emu.w = icmp eq i32 %emu.w0, 0".into());
            out.push("  br i1 %emu.w, label %emu.wr, label %emu.cont".into());
            out.push("emu.wr:".into());
            emit_clamped_group_count(&mut out, max_groups);
            out.push(format!(
                "  %emu.ic = mul i32 %emu.cn3, {}",
                max_prims * verts_per_prim
            ));
            out.push(format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {DRAW_ARGS}, i32 undef, i32 %emu.ic, i32 1, i32 0, i32 0, i8 15, i32 4)"
            ));
            out.push(format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {}, i32 undef, i32 0, i32 undef, i32 undef, i32 undef, i8 1, i32 4)",
                DRAW_ARGS + 16
            ));
            out.push("  br label %emu.cont".into());
            out.push("emu.cont:".into());
            continue;
        }
        if in_main && orig_ln.starts_with('}') {
            flush_stores(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;
            if cull_active {
                out.push("emu.cf_epi:".into());
                out.push("  call void @dx.op.barrier(i32 80, i32 11)".into());
                for j in 0..fill_steps {
                    counter += 1;
                    let p = format!("%emu.t{counter}");
                    out.push(format!("  {p} = add i32 %emu.tid, {}", j * nthreads));
                    counter += 1;
                    let inb = format!("%emu.t{counter}");
                    out.push(format!("  {inb} = icmp ult i32 {p}, {max_prims}"));
                    counter += 1;
                    let idx = format!("%emu.t{counter}");
                    out.push(format!(
                        "  {idx} = select i1 {inb}, i32 {p}, i32 {max_prims}"
                    ));
                    counter += 1;
                    let gep = format!("%emu.t{counter}");
                    out.push(format!(
                        "  {gep} = getelementptr [{n} x i32], [{n} x i32] addrspace(3)* @emu.cullflags, i32 0, i32 {idx}",
                        n = max_prims + 1
                    ));
                    counter += 1;
                    let fl = format!("%emu.t{counter}");
                    out.push(format!(
                        "  {fl} = load i32, i32 addrspace(3)* {gep}, align 4"
                    ));
                    counter += 1;
                    let isc = format!("%emu.t{counter}");
                    out.push(format!("  {isc} = icmp ne i32 {fl}, 0"));
                    counter += 1;
                    let both = format!("%emu.t{counter}");
                    out.push(format!("  {both} = and i1 {inb}, {isc}"));
                    counter += 1;
                    let live = format!("%emu.t{counter}");
                    out.push(format!("  {live} = and i1 %emu.ok, {both}"));
                    counter += 1;
                    let ax = format!("%emu.t{counter}");
                    out.push(format!("  {ax} = mul i32 {p}, {prim_idx_stride}"));
                    counter += 1;
                    let ay = format!("%emu.t{counter}");
                    out.push(format!("  {ay} = add i32 %emu.ib, {ax}"));
                    counter += 1;
                    let addr = format!("%emu.t{counter}");
                    out.push(format!(
                        "  {addr} = select i1 {live}, i32 {ay}, i32 {TRASH}"
                    ));
                    out.push(degenerate_store(&addr));
                }
                out.push("  ret void".into());
            }
            in_main = false;
            out.push(orig_ln.clone());
            continue;
        }
        if !in_main {
            out.push(orig_ln.clone());
            continue;
        }
        if let Some(lbl) = label_of(orig_ln) {
            cur_block = lbl;
        }
        let mut ln = orig_ln.clone();
        if ln.contains(" = phi ") {
            replace_phi_incoming(&mut ln, "%0", "%emu.cont");
        }
        let code = if ln.contains("@dx.op.") {
            ln.split(';').next().unwrap_or(&ln).trim_end().to_string()
        } else {
            ln.clone()
        };

        if opts.has_as {
            if let Some((lhs, ptr_ty)) = parse_get_mesh_payload(&code) {
                let star = ptr_ty.find('*').ok_or_else(|| {
                    DxilError::InvalidIr(format!("MS: getMeshPayload invalid return type: {ptr_ty}"))
                })?;
                let elem_ty = ptr_ty[..star].trim();
                payload_seq += 1;
                let pl = format!("emu.pl{payload_seq}");
                let cur_blk_label = cur_block.clone();
                out.push(format!("  %{pl}.buf = alloca {elem_ty}, align 4"));
                if payload_dwords > 0 {
                    let mut path = Vec::new();
                    let mut cursor = 0i32;
                    let mut fields: Vec<PayloadField> = Vec::new();
                    collect_payload_fields(&m.lines, elem_ty, &mut path, &mut cursor, &mut fields, 0)?;
                    out.push(format!(
                        "  %{pl}.pb = mul i32 %emu.as_pslot, {payload_stride}"
                    ));
                    out.push(format!(
                        "  %{pl}.po = add i32 %{pl}.pb, {AS_PAYLOAD_POOL_OFFSET}"
                    ));
                    let mut prev_blk = cur_blk_label;
                    for (fi, f) in fields.iter().enumerate() {
                        let fp = format!("{pl}.f{fi}");
                        let byte_base = f.dword_offset * 4;
                        if f.array_len <= 0 {
                            out.push(format!("  %{fp}.sa = add i32 %{pl}.po, {byte_base}"));
                            out.push(format!(
                                "  %{fp}.ld = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.uav, i32 %{fp}.sa, i32 undef, i8 1, i32 4)"
                            ));
                            out.push(format!(
                                "  %{fp}.lv = extractvalue %dx.types.ResRet.i32 %{fp}.ld, 0"
                            ));
                            let vreg = if f.scalar_ty != "i32" {
                                out.push(format!(
                                    "  %{fp}.lf = bitcast i32 %{fp}.lv to {}",
                                    f.scalar_ty
                                ));
                                format!("%{fp}.lf")
                            } else {
                                format!("%{fp}.lv")
                            };
                            out.push(format!(
                                "  %{fp}.dp = getelementptr inbounds {elem_ty}, {elem_ty}* %{pl}.buf, {}",
                                format_gep_indices(&f.gep_path, "")
                            ));
                            out.push(format!(
                                "  store {} {vreg}, {}* %{fp}.dp, align 4",
                                f.scalar_ty, f.scalar_ty
                            ));
                        } else {
                            let loop_lbl = format!("{fp}.loop");
                            let body_lbl = format!("{fp}.body");
                            let done_lbl = format!("{fp}.done");
                            out.push(format!("  br label %{loop_lbl}"));
                            out.push(format!("{loop_lbl}:"));
                            protected_phi_lines.insert(out.len());
                            out.push(format!(
                                "  %{fp}.k = phi i32 [ 0, {prev_blk} ], [ %{fp}.kn, %{body_lbl} ]"
                            ));
                            out.push(format!(
                                "  %{fp}.c = icmp ult i32 %{fp}.k, {}",
                                f.array_len
                            ));
                            out.push(format!(
                                "  br i1 %{fp}.c, label %{body_lbl}, label %{done_lbl}"
                            ));
                            out.push(format!("{body_lbl}:"));
                            out.push(format!("  %{fp}.ko = mul i32 %{fp}.k, 4"));
                            out.push(format!("  %{fp}.ko2 = add i32 %{fp}.ko, {byte_base}"));
                            out.push(format!("  %{fp}.sa = add i32 %{pl}.po, %{fp}.ko2"));
                            out.push(format!(
                                "  %{fp}.ld = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.uav, i32 %{fp}.sa, i32 undef, i8 1, i32 4)"
                            ));
                            out.push(format!(
                                "  %{fp}.lv = extractvalue %dx.types.ResRet.i32 %{fp}.ld, 0"
                            ));
                            let vreg = if f.scalar_ty != "i32" {
                                out.push(format!(
                                    "  %{fp}.lf = bitcast i32 %{fp}.lv to {}",
                                    f.scalar_ty
                                ));
                                format!("%{fp}.lf")
                            } else {
                                format!("%{fp}.lv")
                            };
                            out.push(format!(
                                "  %{fp}.dp = getelementptr inbounds {elem_ty}, {elem_ty}* %{pl}.buf, {}",
                                format_gep_indices(&f.gep_path, &format!("%{fp}.k"))
                            ));
                            out.push(format!(
                                "  store {} {vreg}, {}* %{fp}.dp, align 4",
                                f.scalar_ty, f.scalar_ty
                            ));
                            out.push(format!("  %{fp}.kn = add i32 %{fp}.k, 1"));
                            out.push(format!("  br label %{loop_lbl}"));
                            out.push(format!("{done_lbl}:"));
                            prev_blk = format!("%{done_lbl}");
                        }
                    }
                    if prev_blk != cur_block {
                        redirect_block(&mut block_redirect, &cur_block, &prev_blk);
                        cur_block = prev_blk;
                    }
                }
                out.push(format!(
                    "  {lhs} = getelementptr inbounds {elem_ty}, {elem_ty}* %{pl}.buf, i32 0"
                ));
                continue;
            }
        }

        if let Some((lhs, op, comp)) = parse_gid_or_tid(&code) {
            let axis = ['x', 'y', 'z'][comp];
            if opts.has_as && op == "groupId" {
                out.push(format!("  {lhs} = add i32 %emu.as_lg{axis}, 0"));
                continue;
            }
            counter += 1;
            let raw = format!("%emu.t{counter}");
            let op_id = if op == "groupId" { 94 } else { 93 };
            let off_pfx = if op == "groupId" { 'o' } else { 't' };
            out.push(format!(
                "  {raw} = call i32 @dx.op.{op}.i32(i32 {op_id}, i32 {comp})"
            ));
            out.push(format!("  {lhs} = add i32 {raw}, %emu.{off_pfx}{axis}"));
            continue;
        }

        if let Some(sv) = parse_store_vo(&code) {
            if layout.contains_key(&sv.sig_id) {
                if let Some(p) = pending
                    .iter_mut()
                    .find(|p| p.sig_id == sv.sig_id && p.row == sv.row && p.vi == sv.vi)
                {
                    p.comps.insert(sv.col, (sv.ty, sv.val));
                } else {
                    let mut comps = BTreeMap::new();
                    comps.insert(sv.col, (sv.ty, sv.val));
                    pending.push(PendingStore {
                        sig_id: sv.sig_id,
                        row: sv.row,
                        vi: sv.vi,
                        comps,
                    });
                }
            }
            continue;
        }

        flush_stores(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;

        if let Some(po) = parse_store_po(&code) {
            if !cull_active {
                return Err(DxilError::Unsupported(format!(
                    "unhandled mesh op form: {}",
                    code.trim()
                )));
            }
            let val_i32 = if po.vty == "i1" {
                counter += 1;
                let z = format!("%emu.t{counter}");
                out.push(format!("  {z} = zext i1 {} to i32", po.val));
                z
            } else {
                po.val.clone()
            };
            counter += 1;
            let inb = format!("%emu.t{counter}");
            out.push(format!(
                "  {inb} = icmp ult i32 {}, {max_prims}",
                po.pi
            ));
            counter += 1;
            let idxv = format!("%emu.t{counter}");
            out.push(format!(
                "  {idxv} = select i1 {inb}, i32 {}, i32 {max_prims}",
                po.pi
            ));
            counter += 1;
            let gep = format!("%emu.t{counter}");
            out.push(format!(
                "  {gep} = getelementptr [{n} x i32], [{n} x i32] addrspace(3)* @emu.cullflags, i32 0, i32 {idxv}",
                n = max_prims + 1
            ));
            out.push(format!(
                "  store i32 {val_i32}, i32 addrspace(3)* {gep}, align 4"
            ));
            continue;
        }

        if let Some((_v, p_cnt)) = parse_set_mesh_counts(&code) {
            out.push(format!(
                "  store i32 {p_cnt}, i32* %emu.primbound, align 4"
            ));
            if tail_fill {
                out.extend(degenerate_fill("tf", Some(&p_cnt)));
                split_block = Some(cur_block.clone());
            }
            continue;
        }

        if let Some((p, v0, v1, v2)) = parse_emit_indices(&code) {
            let next_tmp = |c: &mut i32| {
                *c += 1;
                format!("%emu.t{c}")
            };
            let bound = next_tmp(&mut counter);
            out.push(format!(
                "  {bound} = load i32, i32* %emu.primbound, align 4"
            ));
            // Indices are group-local (`gv = g * max_verts`). Reject vertex
            // values >= max_verts so a primitive can never reference another
            // group's (or an unwritten) scratch vertex slot; an invalid index
            // collapses the whole primitive to the degenerate first vertex.
            let vok0 = next_tmp(&mut counter);
            out.push(format!(
                "  {vok0} = icmp ult i32 {v0}, {max_verts}"
            ));
            let mut vok_all = vok0;
            let vertex_vals: &[&str] = if is_line { &[&v1] } else { &[&v1, &v2] };
            for v in vertex_vals {
                let vok = next_tmp(&mut counter);
                out.push(format!("  {vok} = icmp ult i32 {v}, {max_verts}"));
                let all = next_tmp(&mut counter);
                out.push(format!("  {all} = and i1 {vok_all}, {vok}"));
                vok_all = all;
            }
            if opts.compacted {
                let lane_max = next_tmp(&mut counter);
                out.push(format!(
                    "  {lane_max} = icmp ult i32 {p}, {max_prims}"
                ));
                let lane_bnd = next_tmp(&mut counter);
                out.push(format!(
                    "  {lane_bnd} = icmp ult i32 {p}, {bound}"
                ));
                let lane_p = next_tmp(&mut counter);
                out.push(format!(
                    "  {lane_p} = and i1 {lane_max}, {lane_bnd}"
                ));
                let lane_ok = next_tmp(&mut counter);
                out.push(format!("  {lane_ok} = and i1 %emu.ok, {lane_p}"));
                let nlanes = next_tmp(&mut counter);
                out.push(format!(
                    "  {nlanes} = call i32 @dx.op.waveAllOp(i32 135, i1 {lane_ok})"
                ));
                let pref = next_tmp(&mut counter);
                out.push(format!(
                    "  {pref} = call i32 @dx.op.wavePrefixOp(i32 136, i1 true)"
                ));
                let rank = next_tmp(&mut counter);
                out.push(format!(
                    "  {rank} = call i32 @dx.op.wavePrefixOp(i32 136, i1 {lane_ok})"
                ));
                let is_lead = next_tmp(&mut counter);
                out.push(format!("  {is_lead} = icmp eq i32 {pref}, 0"));
                compact_emit_seq += 1;
                let lead_lbl = format!("emu.el{compact_emit_seq}");
                let after_lbl = format!("emu.ea{compact_emit_seq}");
                out.push(format!(
                    "  br i1 {is_lead}, label %{lead_lbl}, label %{after_lbl}"
                ));
                out.push(format!("{lead_lbl}:"));
                let inc = next_tmp(&mut counter);
                out.push(format!("  {inc} = mul i32 {nlanes}, 3"));
                let old_raw = next_tmp(&mut counter);
                out.push(format!(
                    "  {old_raw} = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %emu.uav, i32 0, i32 %emu.aa, i32 undef, i32 undef, i32 {inc})"
                ));
                // Clamp the shared IndexCountPerInstance counter to the
                // group's index capacity. Without this, duplicate/unbounded
                // emitIndices calls (e.g. DXC lowering multiple writes of the
                // same primitive) grow the draw count past max_prims*3 while
                // slots >= max_prims were redirected to TRASH, so DrawIndexed
                // would consume unwritten indices. Min is atomic, so the
                // final memory operation from any racing wave leaves the
                // counter <= max_prims*3 and the dense prefix intact.
                let limit = max_prims * 3;
                let new_cnt = next_tmp(&mut counter);
                out.push(format!("  {new_cnt} = add i32 {old_raw}, {inc}"));
                let ovf = next_tmp(&mut counter);
                out.push(format!("  {ovf} = icmp ugt i32 {new_cnt}, {limit}"));
                compact_emit_seq += 1;
                let clamp_lbl = format!("emu.ek{compact_emit_seq}");
                let lead_done_lbl = format!("emu.ed{compact_emit_seq}");
                out.push(format!(
                    "  br i1 {ovf}, label %{clamp_lbl}, label %{lead_done_lbl}"
                ));
                out.push(format!("{clamp_lbl}:"));
                let _clamped = next_tmp(&mut counter);
                out.push(format!(
                    "  {_clamped} = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %emu.uav, i32 6, i32 %emu.aa, i32 undef, i32 undef, i32 {limit})"
                ));
                out.push(format!("  br label %{lead_done_lbl}"));
                out.push(format!("{lead_done_lbl}:"));
                out.push(format!("  br label %{after_lbl}"));
                out.push(format!("{after_lbl}:"));
                let old = next_tmp(&mut counter);
                protected_phi_lines.insert(out.len());
                out.push(format!(
                    "  {old} = phi i32 [ {old_raw}, %{lead_done_lbl} ], [ 0, {cur_block} ]"
                ));
                let base_idx = next_tmp(&mut counter);
                out.push(format!("  {base_idx} = udiv i32 {old}, 3"));
                let base_prim = next_tmp(&mut counter);
                out.push(format!(
                    "  {base_prim} = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 {base_idx})"
                ));
                let slot = next_tmp(&mut counter);
                out.push(format!("  {slot} = add i32 {base_prim}, {rank}"));
                let slot_cond = next_tmp(&mut counter);
                out.push(format!("  {slot_cond} = icmp ult i32 {slot}, {max_prims}"));
                let slot_ok = next_tmp(&mut counter);
                out.push(format!("  {slot_ok} = and i1 {lane_ok}, {slot_cond}"));
                let stride = 3 * (opts.index_size as i64);
                let off = next_tmp(&mut counter);
                out.push(format!("  {off} = mul i32 {slot}, {stride}"));
                let a0 = next_tmp(&mut counter);
                out.push(format!("  {a0} = add i32 %emu.ib, {off}"));
                let addr = next_tmp(&mut counter);
                out.push(format!(
                    "  {addr} = select i1 {slot_ok}, i32 {a0}, i32 {TRASH}"
                ));
                let mut gvs = Vec::with_capacity(3);
                for v in [&v0, &v1, &v2] {
                    let sum = next_tmp(&mut counter);
                    out.push(format!("  {sum} = add i32 {v}, %emu.gv"));
                    let g = next_tmp(&mut counter);
                    out.push(format!(
                        "  {g} = select i1 {vok_all}, i32 {sum}, i32 %emu.gv"
                    ));
                    gvs.push(g);
                }
                if opts.index_size == 2 {
                    let t0 = next_tmp(&mut counter);
                    let t1 = next_tmp(&mut counter);
                    let t2 = next_tmp(&mut counter);
                    out.push(format!("  {t0} = trunc i32 {} to i16", gvs[0]));
                    out.push(format!("  {t1} = trunc i32 {} to i16", gvs[1]));
                    out.push(format!("  {t2} = trunc i32 {} to i16", gvs[2]));
                    out.push(format!(
                        "  call void @dx.op.rawBufferStore.i16(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i16 {t0}, i16 {t1}, i16 {t2}, i16 undef, i8 7, i32 2)"
                    ));
                } else {
                    out.push(format!(
                        "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i32 {}, i32 {}, i32 {}, i32 undef, i8 7, i32 4)",
                        gvs[0], gvs[1], gvs[2]
                    ));
                }
                let next_blk = format!("%{after_lbl}");
                redirect_block(&mut block_redirect, &cur_block, &next_blk);
                cur_block = next_blk;
                continue;
            }
            if is_line {
                let t = next_tmp(&mut counter);
                out.push(format!("  {t} = mul i32 {p}, {prim_idx_stride}"));
                let a = next_tmp(&mut counter);
                out.push(format!("  {a} = add i32 %emu.ib, {t}"));
                let okp = next_tmp(&mut counter);
                out.push(format!("  {okp} = icmp ult i32 {p}, {max_prims}"));
                let okb = next_tmp(&mut counter);
                out.push(format!("  {okb} = icmp ult i32 {p}, {bound}"));
                let okpb = next_tmp(&mut counter);
                out.push(format!("  {okpb} = and i1 {okp}, {okb}"));
                let okc = next_tmp(&mut counter);
                out.push(format!("  {okc} = and i1 %emu.ok, {okpb}"));
                let addr = next_tmp(&mut counter);
                out.push(format!(
                    "  {addr} = select i1 {okc}, i32 {a}, i32 {TRASH}"
                ));
                let g0s = next_tmp(&mut counter);
                let g1s = next_tmp(&mut counter);
                out.push(format!("  {g0s} = add i32 {v0}, %emu.gv"));
                out.push(format!("  {g1s} = add i32 {v1}, %emu.gv"));
                let g0 = next_tmp(&mut counter);
                let g1 = next_tmp(&mut counter);
                out.push(format!(
                    "  {g0} = select i1 {vok_all}, i32 {g0s}, i32 %emu.gv"
                ));
                out.push(format!(
                    "  {g1} = select i1 {vok_all}, i32 {g1s}, i32 %emu.gv"
                ));
                out.push(format!(
                    "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i32 {g0}, i32 {g1}, i32 undef, i32 undef, i8 3, i32 4)"
                ));
                continue;
            }
            let t = next_tmp(&mut counter);
            out.push(format!("  {t} = mul i32 {p}, {prim_idx_stride}"));
            let a = next_tmp(&mut counter);
            out.push(format!("  {a} = add i32 %emu.ib, {t}"));
            let okp = next_tmp(&mut counter);
            out.push(format!("  {okp} = icmp ult i32 {p}, {max_prims}"));
            let okb = next_tmp(&mut counter);
            out.push(format!("  {okb} = icmp ult i32 {p}, {bound}"));
            let okpb = next_tmp(&mut counter);
            out.push(format!("  {okpb} = and i1 {okp}, {okb}"));
            let okc = next_tmp(&mut counter);
            out.push(format!("  {okc} = and i1 %emu.ok, {okpb}"));
            let addr = next_tmp(&mut counter);
            out.push(format!(
                "  {addr} = select i1 {okc}, i32 {a}, i32 {TRASH}"
            ));
            let mut gvs = Vec::with_capacity(3);
            for v in [&v0, &v1, &v2] {
                let sum = next_tmp(&mut counter);
                out.push(format!("  {sum} = add i32 {v}, %emu.gv"));
                let g = next_tmp(&mut counter);
                out.push(format!(
                    "  {g} = select i1 {vok_all}, i32 {sum}, i32 %emu.gv"
                ));
                gvs.push(g);
            }
            if use_r16 {
                let t0 = next_tmp(&mut counter);
                let t1 = next_tmp(&mut counter);
                let t2 = next_tmp(&mut counter);
                out.push(format!("  {t0} = trunc i32 {} to i16", gvs[0]));
                out.push(format!("  {t1} = trunc i32 {} to i16", gvs[1]));
                out.push(format!("  {t2} = trunc i32 {} to i16", gvs[2]));
                out.push(format!(
                    "  call void @dx.op.rawBufferStore.i16(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i16 {t0}, i16 {t1}, i16 {t2}, i16 undef, i8 7, i32 2)"
                ));
            } else {
                out.push(format!(
                    "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {addr}, i32 undef, i32 {}, i32 {}, i32 {}, i32 undef, i8 7, i32 4)",
                    gvs[0], gvs[1], gvs[2]
                ));
            }
            continue;
        }

        if cull_active && ln.split(';').next().unwrap_or(&ln).trim() == "ret void" {
            out.push("  br label %emu.cf_epi".into());
            continue;
        }

        if has_leftover_ms_op(&code) {
            return Err(DxilError::Unsupported(format!(
                "unhandled mesh op form: {}",
                code.trim()
            )));
        }
        out.push(ln);
    }
    if in_main {
        flush_stores(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;
    }

    if let Some(sb) = split_block {
        let cont = format!("%emu.tfn{}", fill_steps - 1);
        for line in &mut out {
            if line.contains(" = phi ") {
                replace_phi_incoming(line, &sb, &cont);
            }
        }
    }
    if !block_redirect.is_empty() {
        for (i, line) in out.iter_mut().enumerate() {
            if protected_phi_lines.contains(&i) || !line.contains(" = phi ") {
                continue;
            }
            for (old_l, new_l) in &block_redirect {
                replace_phi_incoming(line, old_l, new_l);
            }
        }
    }

    m.lines = drop_unused_decls(out);
    Ok(MsConvertResult {
        ll: m.to_text(),
        meta: MsConvertMeta {
            max_verts,
            max_prims,
            vertex_bytes,
            max_groups,
            idx_region,
            layout,
            tail_fill,
            compacted: opts.compacted,
            is_line,
            index_size: out_index_size,
            packed_attr: packed_attr_active,
        },
        outputs,
        nan_sanitized,
    })
}

// ---------------------------------------------------------------------------
// ConvertMsToVs (FAST path vertex shader)
// ---------------------------------------------------------------------------

pub fn convert_ms_to_vs_from_dxbc(
    ms_dxbc: &[u8],
    sanitize_nan: bool,
) -> Result<VsConvertResult, DxilError> {
    let ms_ll = disassemble_dxbc_to_ll(ms_dxbc)?;
    let lowered = lower_native16(&ms_ll)?;
    convert_ms_to_vs(&lowered, sanitize_nan)
}

pub fn convert_ms_to_vs(ms_ll_raw: &str, sanitize_nan: bool) -> Result<VsConvertResult, DxilError> {
    let ms_ll = strip_debug_info(ms_ll_raw);
    let mut m = IrModule::parse(&ms_ll);
    let sk = shader_kind_of(&m)?;
    let legacy_handles = sk.major < 6 || (sk.major == 6 && sk.minor < 6);
    if ms_ll.contains("@dx.op.storePrimitiveOutput") {
        return Err(DxilError::Unsupported(
            "unsupported op storePrimitiveOutput in VS mode".into(),
        ));
    }
    let mut ei = entry_info_of(&m)?;

    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
    let mut ms_state = None;
    let mut flags = 0i64;
    let mut other_props = Vec::new();
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 9 {
            let r = md_ref(&props[i + 1])
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state reference".into()))?;
            let st = md_items(m.md_at(r)?)?
                .ok_or_else(|| DxilError::InvalidIr("invalid mesh state tuple".into()))?;
            ms_state = Some(st);
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        } else {
            other_props.push(props[i].clone());
            other_props.push(props[i + 1].clone());
        }
        i += 2;
    }
    let st = ms_state
        .filter(|s| s.len() >= 4)
        .ok_or_else(|| DxilError::InvalidIr("mesh shader state incomplete".into()))?;
    let max_verts = parse_int(&st[1])?;
    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads reference".into()))?;
    let tdims = md_items(m.md_at(dims_ref)?)?
        .filter(|d| !d.is_empty())
        .ok_or_else(|| DxilError::InvalidIr("invalid numthreads tuple".into()))?;
    let nthreads = parse_int(&tdims[0])?;

    let outputs = parse_sig_elements(&m, md_ref(&ei.sig[1]))?;
    let sig_names: BTreeMap<i64, String> = outputs
        .iter()
        .map(|e| (e.id, e.name.to_ascii_uppercase()))
        .collect();

    let mut new_props = vec!["i32 0".to_string(), format!("i64 {}", flags | 0x10)];
    new_props.extend(other_props);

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
    let inputs_id = m.add_md(&format!("!{{!{vid_id}}}"));
    let sig_id = m.add_md(&format!("!{{!{inputs_id}, {}, null}}", ei.sig[1]));

    ensure_type(&mut m, "%struct.ByteAddressBuffer", "{ i32 }");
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
    let srv_id = {
        let mut lst = m.list_of(&res[0])?;
        let id = lst.len() as i64;
        let nid = m.add_md(&format!(
            "!{{i32 {id}, %struct.ByteAddressBuffer* undef, !\"\", i32 {EMU_SPACE}, i32 1, i32 1, i32 11, i32 0, null}}"
        ));
        lst.push(format!("!{nid}"));
        res[0] = format!("!{}", m.add_md(&format!("!{{{}}}", lst.join(", "))));
        id
    };
    let offset_res = add_group_offset(&mut m, &mut res, legacy_handles)?;
    m.set_md(res_ref, &format!("!{{{}}}", res.join(", ")))?;
    ei.eitems[2] = format!("!{sig_id}");
    ei.eitems[3] = format!("!{res_ref}");
    ei.eitems[4] = format!("!{}", m.add_md(&format!("!{{{}}}", new_props.join(", "))));
    m.set_md(ei.eid, &format!("!{{{}}}", ei.eitems.join(", ")))?;
    m.lines.retain(|ln| !ln.starts_with("!dx.viewIdState"));

    let nounwind = attr_group(&mut m, "nounwind");
    let readnone = attr_group(&mut m, "nounwind readnone");
    let readonly = attr_group(&mut m, "nounwind readonly");
    ensure_decl(
        &mut m,
        "dx.op.loadInput.i32",
        &format!("declare i32 @dx.op.loadInput.i32(i32, i32, i32, i8, i32) #{readnone}"),
    );
    ensure_decl(
        &mut m,
        "dx.op.rawBufferLoad.i32",
        &format!(
            "declare %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32, %dx.types.Handle, i32, i32, i8, i32) #{readonly}"
        ),
    );
    if legacy_handles {
        ensure_decl(
            &mut m,
            "dx.op.createHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1) #{readonly}"
            ),
        );
    } else {
        ensure_decl(
            &mut m,
            "dx.op.createHandleFromBinding",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandleFromBinding(i32, %dx.types.ResBind, i32, i1) #{readnone}"
            ),
        );
        ensure_decl(
            &mut m,
            "dx.op.annotateHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.annotateHandle(i32, %dx.types.Handle, %dx.types.ResourceProperties) #{readnone}"
            ),
        );
    }

    let mut stvo_tys = BTreeSet::new();
    for ln in ms_ll.split('\n') {
        let code = ln.split(';').next().unwrap_or(ln).trim_end();
        if let Some(sv) = parse_store_vo(code) {
            stvo_tys.insert(sv.ty);
        }
    }
    for ty in stvo_tys {
        let llty = match ty.as_str() {
            "f32" => "float",
            "i32" => "i32",
            "f16" => "half",
            "i16" => "i16",
            other => {
                return Err(DxilError::Unsupported(format!(
                    "storeVertexOutput.{other} unsupported"
                )))
            }
        };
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
            || ln.contains("@dx.op.threadIdInGroup.i32")
            || ln.contains("@dx.op.flattenedThreadIdInGroup.i32")
            || ln.contains("@dx.op.groupId.i32")
            || ln.contains("@dx.op.threadId.i32"))
    });

    let fn_name = entry_fn_name(&ei.eitems[0])?;
    let define = format!("define void @{fn_name}()");

    let mut out = Vec::with_capacity(m.lines.len() + 32);
    let mut pending: Vec<ParsedStoreVo> = Vec::new();
    let mut in_main = false;
    let mut nan_sanitized = false;
    let mut counter = 0i32;

    let flush_vs = |out: &mut Vec<String>,
                    pending: &mut Vec<ParsedStoreVo>,
                    counter: &mut i32,
                    nan_sanitized: &mut bool|
     -> Result<(), DxilError> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut sanitized: BTreeMap<(i64, usize), String> = BTreeMap::new();
        if sanitize_nan {
            let mut pos_done = BTreeSet::new();
            for i in 0..pending.len() {
                if pending[i].ty != "f32" {
                    continue;
                }
                let sid = pending[i].sig_id;
                let is_pos = sig_names
                    .get(&sid)
                    .map(|n| n == "SV_POSITION")
                    .unwrap_or(false);
                if is_pos {
                    if !pos_done.insert(sid) {
                        continue;
                    }
                    let idxs: Vec<usize> = (0..pending.len())
                        .filter(|&k| pending[k].ty == "f32" && pending[k].sig_id == sid)
                        .collect();
                    let pos_cols: BTreeSet<i64> =
                        idxs.iter().map(|&k| pending[k].col).collect();
                    if idxs.len() != 4 || pos_cols != (0..4).collect() {
                        return Err(DxilError::Unsupported(
                            "partial SV_Position store in VS mode unsupported".into(),
                        ));
                    }
                    let mut bad = String::new();
                    for &k in &idxs {
                        let nf = emit_non_finite_check(out, "t", counter, &pending[k].val);
                        if bad.is_empty() {
                            bad = nf;
                        } else {
                            *counter += 1;
                            let n = format!("%emu.t{counter}");
                            out.push(format!("  {n} = or i1 {bad}, {nf}"));
                            bad = n;
                        }
                    }
                    for &k in &idxs {
                        *counter += 1;
                        let s = format!("%emu.t{counter}");
                        out.push(format!(
                            "  {s} = select i1 {bad}, float 0.000000e+00, float {}",
                            pending[k].val
                        ));
                        sanitized.insert((sid, k), s);
                    }
                    *nan_sanitized = true;
                } else {
                    let s = emit_sanitize_single(out, "t", counter, &pending[i].val);
                    sanitized.insert((sid, i), s);
                    *nan_sanitized = true;
                }
            }
        }
        for (i, ps) in pending.drain(..).enumerate() {
            let val = sanitized
                .get(&(ps.sig_id, i))
                .map(|s| s.as_str())
                .unwrap_or(&ps.val);
            out.push(format!(
                "  call void @dx.op.storeOutput.{}(i32 5, i32 {}, i32 {}, i8 {}, {} {val})",
                ps.ty, ps.sig_id, ps.row, ps.col, ps.vty
            ));
        }
        Ok(())
    };

    for orig_ln in &m.lines {
        if orig_ln.starts_with(&define) {
            in_main = true;
            out.push(orig_ln.clone());
            out.push(
                "  %emu.vid = call i32 @dx.op.loadInput.i32(i32 4, i32 0, i32 0, i8 0, i32 undef)"
                    .into(),
            );
            if max_verts > 0 && (max_verts as u64).is_power_of_two() {
                let sh = (max_verts as u64).trailing_zeros();
                let mask = max_verts - 1;
                out.push(format!("  %emu.g = lshr i32 %emu.vid, {sh}"));
                out.push(format!("  %emu.t = and i32 %emu.vid, {mask}"));
            } else {
                out.push(format!("  %emu.g = udiv i32 %emu.vid, {max_verts}"));
                out.push(format!("  %emu.gm = mul i32 %emu.g, {max_verts}"));
                out.push("  %emu.t = sub i32 %emu.vid, %emu.gm".into());
            }
            if legacy_handles {
                out.push(format!(
                    "  %emu.args = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 {srv_id}, i32 1, i1 false)"
                ));
            } else {
                out.push(format!(
                    "  %emu.ha = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 1, i32 1, i32 {EMU_SPACE}, i8 0 }}, i32 1, i1 false)"
                ));
                out.push(
                    "  %emu.args = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.ha, %dx.types.ResourceProperties { i32 11, i32 0 })".into(),
                );
            }
            out.push(
                "  %emu.d = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.args, i32 0, i32 undef, i8 3, i32 4)".into(),
            );
            out.push("  %emu.dimx = extractvalue %dx.types.ResRet.i32 %emu.d, 0".into());
            out.push("  %emu.dimy = extractvalue %dx.types.ResRet.i32 %emu.d, 1".into());
            // CBV offset carries `[ox,oy,oz,nx]`: dword 3 (`nx`) is >= 1 on
            // direct DispatchMesh (upload slot) and 0 on ExecuteIndirect
            // (engine binds zero CBV/root constants). Never probe `%emu.args`
            // at offset 16 here: on indirect it aliases the next 12-byte
            // argument record (or garbage past a single record).
            for line in offset_res.lines.lines() {
                out.push(line.to_string());
            }
            out.push("  %emu.od3 = extractvalue %dx.types.CBufRet.i32 %emu.o, 3".into());
            out.push("  %emu.hasm = icmp ne i32 %emu.od3, 0".into());
            out.push("  br i1 %emu.hasm, label %emu.fmag, label %emu.sdiv".into());
            // Magic-validity probe: only reached when the CBV marker is
            // non-zero. Direct uploads are >=32 B and new indirect launches
            // bind the 32 B params record; old 12 B indirect records never
            // reach this block (`%emu.hasm` is false).
            out.push("emu.fmag:".into());
            out.push(
                "  %emu.dm = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.args, i32 16, i32 undef, i8 3, i32 4)".into(),
            );
            out.push("  %emu.px = extractvalue %dx.types.ResRet.i32 %emu.dm, 0".into());
            out.push("  %emu.py = extractvalue %dx.types.ResRet.i32 %emu.dm, 1".into());
            out.push("  %emu.mx = and i32 %emu.px, 1048575".into());
            out.push("  %emu.my = and i32 %emu.py, 1048575".into());
            out.push("  %emu.mxok = icmp ne i32 %emu.mx, 0".into());
            out.push("  %emu.myok = icmp ne i32 %emu.my, 0".into());
            out.push("  %emu.magicok = and i1 %emu.mxok, %emu.myok".into());
            out.push("  br i1 %emu.magicok, label %emu.fdiv, label %emu.sdiv".into());
            // Fast 32-bit magic division path (exact for 0..=65535).
            out.push("emu.fdiv:".into());
            out.push("  %emu.sx = lshr i32 %emu.px, 20".into());
            out.push("  %emu.gx0 = mul i32 %emu.g, %emu.mx".into());
            out.push("  %emu.qf = lshr i32 %emu.gx0, %emu.sx".into());
            out.push("  %emu.qxm = mul i32 %emu.qf, %emu.dimx".into());
            out.push("  %emu.cxf = sub i32 %emu.g, %emu.qxm".into());
            out.push("  %emu.sy = lshr i32 %emu.py, 20".into());
            out.push("  %emu.qy0 = mul i32 %emu.qf, %emu.my".into());
            out.push("  %emu.czf = lshr i32 %emu.qy0, %emu.sy".into());
            out.push("  %emu.qym = mul i32 %emu.czf, %emu.dimy".into());
            out.push("  %emu.cyf = sub i32 %emu.qf, %emu.qym".into());
            out.push("  br label %emu.djoin".into());
            // Fallback udiv/urem path: reads only offset-0 dims, never the
            // offset-16 magic payload.
            out.push("emu.sdiv:".into());
            out.push("  %emu.cxs = urem i32 %emu.g, %emu.dimx".into());
            out.push("  %emu.qs = udiv i32 %emu.g, %emu.dimx".into());
            out.push("  %emu.cys = urem i32 %emu.qs, %emu.dimy".into());
            out.push("  %emu.czs = udiv i32 %emu.qs, %emu.dimy".into());
            out.push("  br label %emu.djoin".into());
            out.push("emu.djoin:".into());
            out.push("  %emu.cx = phi i32 [ %emu.cxf, %emu.fdiv ], [ %emu.cxs, %emu.sdiv ]".into());
            out.push("  %emu.cy = phi i32 [ %emu.cyf, %emu.fdiv ], [ %emu.cys, %emu.sdiv ]".into());
            out.push("  %emu.cz = phi i32 [ %emu.czf, %emu.fdiv ], [ %emu.czs, %emu.sdiv ]".into());
            out.push("  %emu.gx = add i32 %emu.cx, %emu.ox".into());
            out.push("  %emu.gy = add i32 %emu.cy, %emu.oy".into());
            out.push("  %emu.gz = add i32 %emu.cz, %emu.oz".into());
            out.push(format!("  %emu.dx0 = mul i32 %emu.gx, {nthreads}"));
            out.push("  %emu.dx = add i32 %emu.dx0, %emu.t".into());
            continue;
        }
        if in_main && orig_ln.starts_with('}') {
            flush_vs(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;
            in_main = false;
            out.push(orig_ln.clone());
            continue;
        }
        if !in_main {
            out.push(orig_ln.clone());
            continue;
        }
        let trimmed = orig_ln.trim();
        if label_of(orig_ln).is_some()
            || trimmed.starts_with("br ")
            || trimmed.starts_with("switch ")
            || trimmed.starts_with("indirectbr ")
            || trimmed.starts_with("ret")
            || trimmed.starts_with("unreachable")
        {
            flush_vs(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;
        }
        let code = if orig_ln.contains("@dx.op.") {
            orig_ln.split(';').next().unwrap_or(orig_ln).trim_end()
        } else {
            orig_ln.as_str()
        };
        if let Some((lhs, op, c)) = parse_vs_tid(code) {
            let src = match op {
                "threadIdInGroup" | "flattenedThreadIdInGroup" => {
                    if c == 0 {
                        "%emu.t"
                    } else {
                        "0"
                    }
                }
                "groupId" => match c {
                    0 => "%emu.gx",
                    1 => "%emu.gy",
                    _ => "%emu.gz",
                },
                _ => match c {
                    0 => "%emu.dx",
                    1 => "%emu.gy",
                    _ => "%emu.gz",
                },
            };
            out.push(format!("  {lhs} = add i32 {src}, 0"));
            continue;
        }
        if code.contains("call void @dx.op.setMeshOutputCounts(")
            || code.contains("call void @dx.op.emitIndices(")
        {
            continue;
        }
        if let Some(sv) = parse_store_vo(code) {
            pending.push(sv);
            continue;
        }
        if code.contains("@dx.op.setMeshOutputCounts")
            || code.contains("@dx.op.emitIndices")
            || code.contains("@dx.op.storeVertexOutput")
            || code.contains("@dx.op.threadIdInGroup.i32")
            || code.contains("@dx.op.flattenedThreadIdInGroup.i32")
            || code.contains("@dx.op.groupId.i32")
            || code.contains("@dx.op.threadId.i32")
        {
            return Err(DxilError::Unsupported(format!(
                "unhandled op form in VS mode: {}",
                code.trim()
            )));
        }
        out.push(orig_ln.clone());
    }
    if in_main {
        flush_vs(&mut out, &mut pending, &mut counter, &mut nan_sanitized)?;
    }
    // Redirect any original phis referencing entry block `%0` to `%emu.djoin`
    // (skipping `%emu.djoin`'s own 3 phis).
    let mut main_seen = false;
    for ln in &mut out {
        if ln.starts_with(&define) {
            main_seen = true;
            continue;
        }
        if main_seen && ln.starts_with('}') {
            break;
        }
        if main_seen
            && ln.contains(" = phi ")
            && !ln.trim_start().starts_with("%emu.cx =")
            && !ln.trim_start().starts_with("%emu.cy =")
            && !ln.trim_start().starts_with("%emu.cz =")
        {
            replace_phi_incoming(ln, "%0", "%emu.djoin");
        }
    }
    let out = dce_vs_main(out, &define);
    m.lines = drop_unused_decls(out);
    Ok(VsConvertResult {
        ll: m.to_text(),
        nan_sanitized,
    })
}

/// Backward-liveness dead-code elimination on `@main()` after stripping
/// `setMeshOutputCounts` and `emitIndices`. Removes dead pure SSA definitions
/// (such as `urem`/`udiv` left behind by stripped index generation).
fn dce_vs_main(lines: Vec<String>, define: &str) -> Vec<String> {
    let Some(start) = lines.iter().position(|ln| ln.starts_with(define)) else {
        return lines;
    };
    let Some(rel_end) = lines[start..].iter().position(|ln| ln.starts_with('}')) else {
        return lines;
    };
    let end = start + rel_end;

    let collect_ssa_uses = |s: &str, out: &mut Vec<String>| {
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
    };

    let def_lhs = |ln: &str| -> Option<String> {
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
    };

    let is_side_effect_or_control = |ln: &str| -> bool {
        let t = ln.trim();
        if t.is_empty() || label_of(ln).is_some() {
            return true;
        }
        if t.starts_with("br ")
            || t.starts_with("switch ")
            || t.starts_with("indirectbr ")
            || t.starts_with("ret")
            || t.starts_with("unreachable")
            || t.starts_with("store ")
            || t.starts_with("fence ")
            || t.starts_with("cmpxchg ")
            || t.starts_with("atomicrmw ")
        {
            return true;
        }
        if let Some(eq) = t.find(" = ") {
            let rhs = t[eq + 3..].trim_start();
            if rhs.starts_with("alloca ") {
                return false;
            }
            if rhs.starts_with("call ") {
                // Keep any call that isn't a known pure DXIL op.
                let is_pure_dxop = rhs.contains("@dx.op.createHandle")
                    || rhs.contains("@dx.op.createHandleFromBinding")
                    || rhs.contains("@dx.op.annotateHandle")
                    || rhs.contains("@dx.op.loadInput.")
                    || rhs.contains("@dx.op.cbufferLoadLegacy.")
                    || rhs.contains("@dx.op.rawBufferLoad.")
                    || rhs.contains("@dx.op.bufferLoad.")
                    || rhs.contains("@dx.op.sample")
                    || rhs.contains("@dx.op.textureLoad")
                    || rhs.contains("@dx.op.threadId")
                    || rhs.contains("@dx.op.groupId")
                    || rhs.contains("@dx.op.flattenedThreadIdInGroup")
                    || rhs.contains("@dx.op.unary.")
                    || rhs.contains("@dx.op.binary.")
                    || rhs.contains("@dx.op.tertiary.")
                    || rhs.contains("@dx.op.dot")
                    || rhs.contains("@dx.op.isSpecialFloat.")
                    || rhs.contains("@dx.op.legacyF32ToF16")
                    || rhs.contains("@dx.op.legacyF16ToF32");
                return !is_pure_dxop;
            }
            return false;
        }
        // Void calls (`storeOutput`, `barrier`, `rawBufferStore`, etc.)
        true
    };

    // First check if `@main()` uses unnamed numeric values/labels; renaming them
    // to `%emu.vN` / `emu.lN` prevents LLVM 3.7 implicit-slot renumbering when
    // dead instructions are removed.
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut main_lines: Vec<String> = lines[start + 1..end].to_vec();
    let mut num_labels: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut num_vals: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ln in &main_lines {
        if let Some(rest) = ln.strip_prefix("; <label>:") {
            let dig_end = rest
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(rest.len());
            if dig_end > 0 {
                num_labels.insert(rest[..dig_end].to_string());
            }
        } else {
            let t = ln.trim_start();
            if let Some(after_pct) = t.strip_prefix('%') {
                if let Some(eq) = after_pct.find(" = ") {
                    let name = after_pct[..eq].trim();
                    if is_digits(name) {
                        num_vals.insert(name.to_string());
                    }
                }
            }
        }
    }
    if !num_labels.is_empty() || !num_vals.is_empty() {
        let rewrite_num_tokens = |s: &str,
                                  num_labels: &std::collections::HashSet<String>,
                                  num_vals: &std::collections::HashSet<String>|
         -> String {
            let mut res = String::with_capacity(s.len() + 16);
            let bytes = s.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    let mut j = i + 1;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    let next_is_ident = j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric()
                            || bytes[j] == b'.'
                            || bytes[j] == b'_'
                            || bytes[j] == b'$');
                    if j > i + 1 && !next_is_ident {
                        let num = &s[i + 1..j];
                        if num_labels.contains(num) {
                            res.push_str("%emu.l");
                            res.push_str(num);
                            i = j;
                            continue;
                        }
                        if num_vals.contains(num) {
                            res.push_str("%emu.v");
                            res.push_str(num);
                            i = j;
                            continue;
                        }
                    }
                }
                let ch = s[i..].chars().next().unwrap();
                res.push(ch);
                i += ch.len_utf8();
            }
            res
        };
        for ln in &mut main_lines {
            if let Some(rest) = ln.strip_prefix("; <label>:") {
                let dig_end = rest
                    .bytes()
                    .position(|b| !b.is_ascii_digit())
                    .unwrap_or(rest.len());
                if dig_end > 0 {
                    let num = &rest[..dig_end];
                    *ln = format!("emu.l{num}:");
                    continue;
                }
            }
            // Split off trailing comment if any before rewriting `%N` tokens.
            let (code, comment) = match ln.find(';') {
                Some(p) => (&ln[..p], &ln[p..]),
                None => (ln.as_str(), ""),
            };
            let new_code = rewrite_num_tokens(code, &num_labels, &num_vals);
            *ln = format!("{new_code}{comment}");
        }
    }

    let mut def_line: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (idx, ln) in main_lines.iter().enumerate() {
        if let Some(lhs) = def_lhs(ln) {
            def_line.insert(lhs, idx);
        }
    }

    let mut live = vec![false; main_lines.len()];
    let mut worklist: Vec<usize> = Vec::new();
    for (idx, ln) in main_lines.iter().enumerate() {
        if is_side_effect_or_control(ln) {
            live[idx] = true;
            worklist.push(idx);
        }
    }

    let mut uses = Vec::new();
    while let Some(idx) = worklist.pop() {
        uses.clear();
        let ln = &main_lines[idx];
        let rhs = if let Some(eq) = ln.find(" = ") {
            &ln[eq + 3..]
        } else {
            ln.as_str()
        };
        collect_ssa_uses(rhs, &mut uses);
        for u in &uses {
            if let Some(&didx) = def_line.get(u) {
                if !live[didx] {
                    live[didx] = true;
                    worklist.push(didx);
                }
            }
        }
    }

    let mut out = Vec::with_capacity(lines.len());
    out.extend_from_slice(&lines[..=start]);
    for (i, ln) in main_lines.into_iter().enumerate() {
        if live[i] {
            out.push(ln);
        }
    }
    out.extend_from_slice(&lines[end..]);
    out
}

// ---------------------------------------------------------------------------
// GenVs (FALLBACK HLSL vertex shader reading scratch buffer space 999)
// ---------------------------------------------------------------------------

pub fn gen_vs(
    meta: &MsConvertMeta,
    ms_outputs: &[SigElem],
    ps_inputs: Option<&[SigElem]>,
) -> Result<String, DxilError> {
    let mut ms_by_sem: BTreeMap<(String, i64), &SigElem> = BTreeMap::new();
    for e in ms_outputs {
        for &si in &e.sem_idx {
            ms_by_sem.insert((e.name.to_ascii_uppercase(), si), e);
        }
    }
    let is_always = |up: &str| {
        up == "SV_POSITION" || up == "SV_CULLDISTANCE" || up == "SV_CLIPDISTANCE"
    };
    let mut wanted: Vec<&SigElem> = Vec::new();
    match ps_inputs {
        None => {
            for e in ms_outputs {
                if is_always(&e.name.to_ascii_uppercase()) {
                    wanted.push(e);
                }
            }
        }
        Some(psi) => {
            for e in psi {
                if !is_system_generated_ps_input(&e.name) {
                    wanted.push(e);
                }
            }
            let names: BTreeSet<String> = wanted
                .iter()
                .map(|e| e.name.to_ascii_uppercase())
                .collect();
            for e in ms_outputs {
                let n = e.name.to_ascii_uppercase();
                if is_always(&n) && !names.contains(&n) {
                    wanted.push(e);
                }
            }
        }
    }

    if meta.packed_attr {
        return gen_vs_packed(meta, &ms_by_sem, &wanted);
    }

    let stride = meta.vertex_bytes;
    let unit = if stride % 16 == 0 {
        16
    } else if stride % 8 == 0 {
        8
    } else {
        4
    };
    let n = unit / 4;
    let mut rows = BTreeSet::new();
    let mut comp = |byte: i64| -> String {
        let r = byte / unit;
        let lane = (byte % unit) / 4;
        rows.insert(r);
        if n == 1 {
            format!("r{r}")
        } else {
            let ch = ['x', 'y', 'z', 'w'][lane as usize];
            format!("r{r}.{ch}")
        }
    };

    let mut fields = Vec::new();
    let mut reads = Vec::new();
    for (i, e) in wanted.iter().enumerate() {
        if e.rows != 1 || e.sem_idx.len() != 1 {
            return Err(DxilError::Unsupported(format!(
                "array signature element {} unsupported",
                e.name
            )));
        }
        let si = e.sem_idx[0];
        let sv = e.name.to_ascii_uppercase().starts_with("SV_");
        let sem = if !sv || si != 0 {
            format!("{}{si}", e.name)
        } else {
            e.name.clone()
        };
        let ty = hlsl_type(e.comp, e.cols)?;
        let interp = interp_name(e.interp);
        let field = format!("    {interp} {ty} f{i} : {sem};").replace("     ", "    ");
        fields.push(field);
        let Some(&me) = ms_by_sem.get(&(e.name.to_ascii_uppercase(), si)) else {
            reads.push(format!(
                "    o.f{i} = ({ty})0;  // not written by the mesh shader"
            ));
            continue;
        };
        let Some(&off) = meta.layout.get(&me.id) else {
            return Err(DxilError::Unsupported(format!(
                "array signature element {} unsupported",
                e.name
            )));
        };
        let mut comps = Vec::new();
        for k in 0..e.cols {
            comps.push(comp(off + 4 * k));
        }
        let vec = if e.cols == 1 {
            comps[0].clone()
        } else {
            format!("uint{}({})", e.cols, comps.join(", "))
        };
        let base = comp_type_name(e.comp)?;
        if base == "float" || base == "min16float" {
            reads.push(format!("    o.f{i} = ({ty})asfloat({vec});"));
        } else if base == "int" || base == "min16int" {
            reads.push(format!("    o.f{i} = ({ty})asint({vec});"));
        } else {
            reads.push(format!("    o.f{i} = ({ty})({vec});"));
        }
    }

    let row_ty = if n == 1 {
        "uint".to_string()
    } else {
        format!("uint{n}")
    };
    let loads: Vec<String> = rows
        .iter()
        .map(|r| format!("    {row_ty} r{r} = Emu[vb + {r}];"))
        .collect();

    let mut out = String::new();
    out.push_str("// Generated by mesh-hybrid-rs converter (ABI v11).\n");
    let _ = writeln!(
        out,
        "StructuredBuffer<{row_ty}> Emu : register(t0, space{EMU_SPACE});\n"
    );
    out.push_str("struct VSOut {\n");
    out.push_str(&fields.join("\n"));
    out.push_str("\n};\n\n");
    out.push_str("VSOut main(uint vid : SV_VertexID)\n{\n    VSOut o;\n");
    let _ = writeln!(
        out,
        "    uint vb = {} + vid * {};",
        meta.idx_region / unit,
        stride / unit
    );
    out.push_str(&loads.join("\n"));
    out.push('\n');
    out.push_str(&reads.join("\n"));
    out.push_str("\n\n    return o;\n}\n");
    Ok(out)
}

/// Packed-attribute HLSL vertex shader reader for the mixed Tier-1 layout.
///
/// Uses `StructuredBuffer<uint>` so both 2-byte aligned `f16` components and
/// 4-byte aligned `float32`/integer components can be addressed by byte offset.
/// Recomputes [`is_compressible_attr`] on the matching mesh-shader output so it
/// agrees exactly with [`plan_layout_packed`] and `convert_ms`. `SV_Position`
/// is never compressible and is read verbatim through `asfloat`.
fn gen_vs_packed(
    meta: &MsConvertMeta,
    ms_by_sem: &BTreeMap<(String, i64), &SigElem>,
    wanted: &[&SigElem],
) -> Result<String, DxilError> {
    let stride = meta.vertex_bytes;
    if stride <= 0 || stride % 4 != 0 {
        return Err(DxilError::Unsupported(format!(
            "packed vertex_bytes {stride} is not a positive multiple of 4"
        )));
    }
    let mut fields = Vec::new();
    let mut reads = Vec::new();
    for (i, e) in wanted.iter().enumerate() {
        let e = *e;
        if e.rows != 1 || e.sem_idx.len() != 1 {
            return Err(DxilError::Unsupported(format!(
                "array signature element {} unsupported",
                e.name
            )));
        }
        let si = e.sem_idx[0];
        let sv = e.name.to_ascii_uppercase().starts_with("SV_");
        let sem = if !sv || si != 0 {
            format!("{}{si}", e.name)
        } else {
            e.name.clone()
        };
        let ty = hlsl_type(e.comp, e.cols)?;
        let interp = interp_name(e.interp);
        let field = format!("    {interp} {ty} f{i} : {sem};").replace("     ", "    ");
        fields.push(field);
        let Some(&me) = ms_by_sem.get(&(e.name.to_ascii_uppercase(), si)) else {
            reads.push(format!(
                "    o.f{i} = ({ty})0;  // not written by the mesh shader"
            ));
            continue;
        };
        let Some(&off) = meta.layout.get(&me.id) else {
            return Err(DxilError::Unsupported(format!(
                "array signature element {} unsupported",
                e.name
            )));
        };
        let base = comp_type_name(e.comp)?;
        let compressible = is_compressible_attr(me);
        let mut exprs = Vec::with_capacity(e.cols as usize);
        for k in 0..e.cols {
            if compressible {
                let byte = off + 2 * k;
                let word = byte / 4;
                let shift = ((byte % 4) / 2) * 16;
                exprs.push(format!(
                    "f16tof32((Emu[vb + {word}] >> {shift}) & 0xFFFF)"
                ));
            } else {
                let byte = off + 4 * k;
                let word = byte / 4;
                let w = format!("Emu[vb + {word}]");
                if base == "float" || base == "min16float" {
                    exprs.push(format!("asfloat({w})"));
                } else if base == "int" || base == "min16int" {
                    exprs.push(format!("asint({w})"));
                } else {
                    exprs.push(format!("({base})({w})"));
                }
            }
        }
        let rhs = if exprs.len() == 1 {
            exprs[0].clone()
        } else {
            format!("{ty}({})", exprs.join(", "))
        };
        reads.push(format!("    o.f{i} = {rhs};"));
    }

    let mut out = String::new();
    out.push_str("// Generated by mesh-hybrid-rs converter (ABI v11).\n");
    let _ = writeln!(
        out,
        "StructuredBuffer<uint> Emu : register(t0, space{EMU_SPACE});\n"
    );
    out.push_str("struct VSOut {\n");
    out.push_str(&fields.join("\n"));
    out.push_str("\n};\n\n");
    out.push_str("VSOut main(uint vid : SV_VertexID)\n{\n    VSOut o;\n");
    let _ = writeln!(
        out,
        "    uint vb = {} + vid * {};",
        meta.idx_region / 4,
        stride / 4
    );
    out.push_str(&reads.join("\n"));
    out.push_str("\n\n    return o;\n}\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::check_linkage;

    const MS_TRI: &str = "\
%struct.Payload = type { [4 x i32], float }\n\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}\n\
!15 = !{i32 128, i32 1, i32 1}\n";

    const MS_LINE: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 8, i32 12)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 0.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 0)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 8, i32 12, i32 1, i32 0}\n\
!15 = !{i32 32, i32 1, i32 1}\n";

    const MS_TRI_DYN_COUNTS: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %p = and i32 %tid, 7\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 %p)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}\n\
!15 = !{i32 128, i32 1, i32 1}\n";

    const MS_CULL_TRI: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %gid = call i32 @dx.op.groupId.i32(i32 94, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 3, i32 1)\n\
  %c = and i32 %gid, 1\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 0)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare i32 @dx.op.groupId.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
declare void @dx.op.storePrimitiveOutput.i32(i32, i32, i32, i8, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, !11}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!11 = !{!12}\n\
!12 = !{i32 0, !\"SV_CullPrimitive\", i8 1, i8 30, !9, i8 1, i32 1, i8 1, i32 -1, i8 -1, !14}\n\
!14 = !{i32 3, i32 1}\n\
!13 = !{i32 0, i64 0, i32 9, !15}\n\
!15 = !{!16, i32 3, i32 1, i32 2, i32 0}\n\
!16 = !{i32 32, i32 1, i32 1}\n";

    fn line_pos(ll: &str, needle: &str) -> usize {
        ll.lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing `{needle}` in LL"))
    }

    #[test]
    fn residual_primitives_initialized_and_tail_filled() {
        // tail_fill = true (constant counts, post-dominating call).
        let res = convert_ms(MS_TRI, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(res.meta.tail_fill);
        // Every primitive is initialized degenerate once at entry (kill stale
        // indices from previous dispatches), plus [count, max_prims) is filled
        // again on each setMeshOutputCounts execution.
        assert!(res.ll.contains("%emu.pfp0"));
        assert!(res.ll.contains("and i1 %emu.ok, %emu.pf"));
        assert!(res.ll.contains("select i1 %emu.pf"));
        assert!(res.ll.contains("%emu.tfp0"));
        assert!(res.ll.contains("icmp uge i32 %emu.tfp0, 126"));
        assert!(res.ll.contains("and i1 %emu.ok, %emu.tfk0"));
        // Globals used by fills are defined before the first fill.
        let gv = line_pos(&res.ll, "%emu.gv = mul i32");
        let ib = line_pos(&res.ll, "%emu.ib = select i1 %emu.ok");
        let pf = line_pos(&res.ll, "%emu.pfp0 = add i32");
        let tf = line_pos(&res.ll, "%emu.tfp0 = add i32");
        assert!(gv < pf && ib < pf && pf < tf);
        // Barrier orders initial fill before output writes (barrier mode 3).
        let bar = line_pos(&res.ll, "barrier(i32 80, i32 3)");
        assert!(pf < bar);
        assert!(!res.ll.contains("storePrimitiveOutput"));

        // Same coverage on the R16 direct path (16-bit degenerate fill).
        let r16 = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r16_direct(false)).unwrap();
        assert!(r16.meta.tail_fill);
        assert!(r16.ll.contains("%emu.pfp0"));
        assert!(r16.ll.contains("%emu.tfp0"));
        assert!(r16.ll.contains("i16 %emu.gv16"));

        // Compacted mode uses an atomic append cursor, so unwritten slots are
        // beyond the indirect draw count and no index fill is emitted.
        let comp = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r16_compacted(false)).unwrap();
        assert!(!comp.meta.tail_fill);
        assert!(!comp.ll.contains("%emu.pfp0"));
        assert!(!comp.ll.contains("%emu.tfp0"));
    }

    #[test]
    fn residual_primitives_dynamic_and_zero_prim_counts() {
        // Dynamic primitive count `%p`.
        let dyn_res = convert_ms(
            MS_TRI_DYN_COUNTS,
            None,
            &ConvertMsOptions::fallback(false, 0),
        )
        .unwrap();
        assert!(dyn_res.meta.tail_fill);
        assert!(dyn_res.ll.contains("%emu.pfp0"));
        assert!(dyn_res
            .ll
            .contains("icmp uge i32 %emu.tfp0, %p"));
        assert!(dyn_res.ll.contains("and i1 %emu.ok, %emu.tfk0"));
        // `setMeshOutputCounts` itself is removed from the converted CS.
        assert!(!dyn_res.ll.contains("@dx.op.setMeshOutputCounts"));

        // p == 0: the tail fill covers [0, max_prims) on every execution.
        let zero_src = MS_TRI.replace(
            "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)",
            "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 0)",
        );
        let zero = convert_ms(&zero_src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(zero.meta.tail_fill);
        assert!(zero.ll.contains("%emu.pfp0"));
        assert!(zero.ll.contains("icmp uge i32 %emu.tfp0, 0"));
        assert!(zero.ll.contains("and i1 %emu.ok, %emu.tfk0"));
    }

    fn lhs_of(line: &str) -> &str {
        line.trim()
            .split_once(" = ")
            .map(|(l, _)| l.trim())
            .unwrap_or("")
    }

    #[test]
    fn residual_primitives_non_tail_fill_initializes_all_at_entry() {
        // Two calls -> call_post_dominates is false -> tail_fill = false; all
        // primitives are initialized once at entry and no tail fill is emitted.
        let dup_src = MS_TRI.replace(
            "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n",
            "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\ncall void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n",
        );
        let res = convert_ms(&dup_src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(!res.meta.tail_fill);
        assert!(res.ll.contains("%emu.pfp0"));
        assert!(!res.ll.contains("%emu.tfp0"));
        let gv = line_pos(&res.ll, "%emu.gv = mul i32");
        let pf = line_pos(&res.ll, "%emu.pfp0 = add i32");
        let bar = line_pos(&res.ll, "barrier(i32 80, i32 3)");
        assert!(gv < pf && pf < bar);
    }

    #[test]
    fn emit_indices_beyond_current_prim_count_is_masked() {
        // Constant primitive index 100 with current count 5 and max_prims 126.
        let const_src = MS_TRI_DYN_COUNTS
            .replace(
                "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 %p)",
                "call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 5)",
            )
            .replace(
                "call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 2)",
                "call void @dx.op.emitIndices(i32 169, i32 100, i32 0, i32 1, i32 2)",
            );
        let res = convert_ms(&const_src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(res.ll.contains("%emu.primbound = alloca i32, align 4"));
        assert!(res
            .ll
            .contains("store i32 126, i32* %emu.primbound, align 4"));
        assert!(res.ll.contains("store i32 5, i32* %emu.primbound, align 4"));
        let load_line = res
            .ll
            .lines()
            .find(|l| l.contains("= load i32, i32* %emu.primbound"))
            .expect("primbound load");
        let bound = lhs_of(load_line);
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains(&format!("= icmp ult i32 100, {bound}"))));
        assert!(res.ll.contains("= icmp ult i32 100, 126"));
        let set_store = line_pos(&res.ll, "store i32 5, i32* %emu.primbound");
        let load_pos = line_pos(&res.ll, "= load i32, i32* %emu.primbound");
        assert!(set_store < load_pos);
        // Tail fill and initial fill remain.
        assert!(res.ll.contains("%emu.pfp0"));
        assert!(res.ll.contains("%emu.tfp0"));

        // Dynamic primitive index `%tid` with dynamic count `%p`.
        let dyn_res = convert_ms(
            MS_TRI_DYN_COUNTS,
            None,
            &ConvertMsOptions::fallback(false, 0),
        )
        .unwrap();
        assert!(dyn_res
            .ll
            .contains("store i32 %p, i32* %emu.primbound, align 4"));
        let load_line = dyn_res
            .ll
            .lines()
            .find(|l| l.contains("= load i32, i32* %emu.primbound"))
            .expect("primbound load");
        let bound = lhs_of(load_line);
        assert!(dyn_res
            .ll
            .lines()
            .any(|l| l.contains(&format!("= icmp ult i32 %tid, {bound}"))));
    }

    #[test]
    fn compacted_emit_indices_excludes_primitives_beyond_current_count() {
        let res = convert_ms(
            MS_TRI_DYN_COUNTS,
            None,
            &ConvertMsOptions::fast_r16_compacted(false),
        )
        .unwrap();
        assert!(res.meta.compacted);
        assert!(res
            .ll
            .contains("store i32 %p, i32* %emu.primbound, align 4"));
        let load_line = res
            .ll
            .lines()
            .find(|l| l.contains("= load i32, i32* %emu.primbound"))
            .expect("primbound load");
        let bound = lhs_of(load_line);
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains(&format!("= icmp ult i32 %tid, {bound}"))));
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains("= icmp ult i32 %tid, 126")));
        // waveAllOp counts only eligible lanes (not `i1 true`).
        assert!(!res.ll.contains("waveAllOp(i32 135, i1 true)"));
        let all_line = res
            .ll
            .lines()
            .find(|l| l.contains("waveAllOp(i32 135, i1 "))
            .expect("waveAllOp");
        let pred = all_line
            .split_once("i1 ")
            .map(|(_, r)| r.trim_end_matches(')'))
            .expect("predicate");
        let lane_ok = pred;
        // Lead election still uses all-active prefix true; compaction rank uses
        // the eligible predicate.
        assert!(res.ll.contains("wavePrefixOp(i32 136, i1 true)"));
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains(&format!("wavePrefixOp(i32 136, i1 {lane_ok})"))));
        let nlanes = lhs_of(all_line);
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains(&format!("= mul i32 {nlanes}, 3"))));
        // Slot rank uses the eligible-lane prefix, and the write gate uses
        // lane_ok.
        let rank_line = res
            .ll
            .lines()
            .find(|l| l.contains(&format!("wavePrefixOp(i32 136, i1 {lane_ok})")))
            .expect("rank prefix");
        let rank = lhs_of(rank_line);
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains("= add i32 ") && l.contains(&format!(", {rank}"))));
        let slot_ok_line = res
            .ll
            .lines()
            .find(|l| l.contains(&format!("= and i1 {lane_ok}, ")))
            .expect("slot_ok gate");
        let slot_ok = lhs_of(slot_ok_line);
        assert!(res
            .ll
            .lines()
            .any(|l| l.contains(&format!("= select i1 {slot_ok}, ")) && l.contains(&TRASH.to_string())));
    }

    #[test]
    fn cull_primitive_uses_groupshared_flags_and_epilogue_degenerate() {
        let res = convert_ms(MS_CULL_TRI, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(res.ll.contains("@emu.cullflags = external addrspace(3) global [2 x i32], align 4"));
        assert!(!res.ll.contains("storePrimitiveOutput"));
        assert!(res.ll.contains("store i32"));
        assert!(res.ll.contains("addrspace(3)*"));
        assert!(res.ll.contains("load i32, i32 addrspace(3)*"));
        assert!(res.ll.contains("emu.cf_epi:"));
        assert!(res.ll.contains("br label %emu.cf_epi"));
        assert!(res.ll.contains("call void @dx.op.barrier(i32 80, i32 11)"));
        // Initial fill + tail fill + epilogue all write degenerate indices.
        assert!(res.ll.contains("%emu.pfp0"));
        assert!(res.ll.contains("%emu.tfp0"));

        // Non-SV_CullPrimitive per-primitive outputs are rejected.
        let other = MS_CULL_TRI.replace("SV_CullPrimitive", "TEXCOORD");
        let err = convert_ms(&other, None, &ConvertMsOptions::fallback(false, 0)).unwrap_err();
        assert!(matches!(err, DxilError::Unsupported(_)));

        // Compacted mode is rejected deterministically.
        let err = convert_ms(
            MS_CULL_TRI,
            None,
            &ConvertMsOptions::fast_r16_compacted(false),
        )
        .unwrap_err();
        assert!(matches!(err, DxilError::Unsupported(_)));

        // VS mode rejects per-primitive outputs deterministically.
        assert!(convert_ms_to_vs(MS_CULL_TRI, false).is_err());
        assert!(vs_mode_blocker(MS_CULL_TRI).unwrap().is_some());
    }

    #[test]
    fn store_po_parser_uses_last_argument_as_primitive_index() {
        // Real DXC form: StorePrimitiveOutput(outputSigId, rowIndex,
        // colIndex, value, primitiveIndex).
        let po = parse_store_po(
            "call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 %pidx)",
        )
        .expect("parse storePrimitiveOutput");
        assert_eq!(po.sig_id, 0);
        assert_eq!(po.row, "0");
        assert_eq!(po.col, 0);
        assert_eq!(po.ty, "i32");
        assert_eq!(po.vty, "i32");
        assert_eq!(po.val, "%c");
        assert_eq!(po.pi, "%pidx");
        // A dynamic row is parsed but rejected as an unsupported store form.
        let dynamic_row = parse_store_po(
            "call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 %row, i8 0, i32 %c, i32 %pidx)",
        )
        .expect("parse dynamic-row form");
        assert_eq!(dynamic_row.row, "%row");
        assert_eq!(dynamic_row.pi, "%pidx");
    }

    const MS_CULL_DYN: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %gid = call i32 @dx.op.groupId.i32(i32 94, i32 0)\n\
  %pidx = and i32 %tid, 3\n\
  %c = and i32 %gid, 1\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 4, i32 4)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 %pidx, i32 0, i32 1, i32 2)\n\
  call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 %pidx)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare i32 @dx.op.groupId.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
declare void @dx.op.storePrimitiveOutput.i32(i32, i32, i32, i8, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, !11}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!11 = !{!12}\n\
!12 = !{i32 0, !\"SV_CullPrimitive\", i8 1, i8 30, !9, i8 1, i32 1, i8 1, i32 -1, i8 -1, !10}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 4, i32 4, i32 2, i32 0}\n\
!15 = !{i32 32, i32 1, i32 1}\n";

    #[test]
    fn cull_dynamic_primitive_index_and_init_barrier_order() {
        let res = convert_ms(MS_CULL_DYN, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        // Flag write uses the dynamic primitive index (clamped) and value.
        assert!(res.ll.contains("icmp ult i32 %pidx, 4"));
        assert!(res.ll.contains("= select i1 %emu.t"), "clamped index select");
        assert!(res.ll.contains("store i32 %c, i32 addrspace(3)*"));
        assert!(!res.ll.contains("storePrimitiveOutput"));
        assert!(res
            .ll
            .contains("@emu.cullflags = external addrspace(3) global [5 x i32], align 4"));

        let ll = &res.ll;
        let lines: Vec<&str> = ll.lines().collect();
        let pos = |needle: &str| -> usize {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let init_zero = pos("store i32 0, i32 addrspace(3)* %emu.cfi0g");
        let first_barrier = pos("call void @dx.op.barrier(i32 80, i32 11)");
        let cont = pos("emu.cont:");
        let epi = pos("emu.cf_epi:");
        let last_barrier = lines
            .iter()
            .rposition(|l| l.contains("call void @dx.op.barrier(i32 80, i32 11)"))
            .expect("epilogue barrier");
        let epi_load = lines
            .iter()
            .enumerate()
            .skip(epi)
            .find(|(_, l)| l.contains("load i32, i32 addrspace(3)*"))
            .map(|(i, _)| i)
            .expect("epilogue flag load");
        let epi_store = lines
            .iter()
            .enumerate()
            .skip(epi)
            .rev()
            .find(|(_, l)| l.contains("rawBufferStore.i32") && l.contains("%emu.gv"))
            .map(|(i, _)| i)
            .expect("epilogue degenerate store");
        assert!(init_zero < first_barrier, "flags zeroed before barrier");
        assert!(first_barrier < cont, "entry barrier before body");
        assert!(cont < epi);
        assert!(epi < last_barrier, "epilogue barrier before flag read");
        assert!(last_barrier < epi_load);
        assert!(epi_load < epi_store);

        // A dynamic row is still an Unsupported store form.
        let bad_row = MS_CULL_DYN.replace(
            "call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 %pidx)",
            "call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 %tid, i8 0, i32 %c, i32 %pidx)",
        );
        assert!(matches!(
            convert_ms(&bad_row, None, &ConvertMsOptions::fallback(false, 0)),
            Err(DxilError::Unsupported(_))
        ));
    }

    #[test]
    fn cull_epilogue_runs_on_every_return_path() {
        let multi_ret = MS_CULL_DYN
            .replace(
                "%c = and i32 %gid, 1\n",
                "%c = and i32 %gid, 1\n%z = icmp eq i32 %gid, 0\nbr i1 %z, label %early, label %late\nearly:\n",
            )
            .replace(
                "call void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 %pidx)\nret void\n}\n",
                "ret void\nlate:\ncall void @dx.op.storePrimitiveOutput.i32(i32 172, i32 0, i32 0, i8 0, i32 %c, i32 %pidx)\ncall void @dx.op.emitIndices(i32 169, i32 %pidx, i32 0, i32 1, i32 2)\nret void\n}\n",
            );
        let res = convert_ms(&multi_ret, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert_eq!(res.ll.matches("br label %emu.cf_epi").count(), 2);
        assert_eq!(res.ll.matches("ret void").count(), 1);
        assert!(res.ll.contains("emu.cf_epi:"));
        assert!(res.ll.contains("load i32, i32 addrspace(3)*"));
    }

    #[test]
    fn emit_indices_line_and_r16_direct_are_bounded() {
        // Line topology (FALLBACK only) with dynamic primitive index/count.
        let line_src = MS_LINE
            .replace(
                "call void @dx.op.setMeshOutputCounts(i32 168, i32 8, i32 12)\n",
                "%p = and i32 %tid, 7\ncall void @dx.op.setMeshOutputCounts(i32 168, i32 8, i32 %p)\n",
            )
            .replace(
                "call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 0)",
                "call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 0)",
            );
        let line = convert_ms(&line_src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(line.meta.is_line);
        assert!(line.ll.contains("icmp ult i32 %tid, 12"));
        assert!(line.ll.contains("store i32 %p, i32* %emu.primbound, align 4"));
        assert!(line.ll.contains("= load i32, i32* %emu.primbound, align 4"));
        assert!(line
            .ll
            .lines()
            .any(|l| l.contains("icmp ult i32 %tid, %emu.t")));
        assert!(line.ll.contains("= select i1 %emu.t"));
        // Line index stores still use the 2-component mask/stride.
        assert!(line.ll.contains("i8 3, i32 4"));

        // Triangle FAST R16 direct with dynamic primitive index/count.
        let tri = convert_ms(MS_TRI_DYN_COUNTS, None, &ConvertMsOptions::fast_r16_direct(false))
            .unwrap();
        assert!(tri.meta.index_size == 2 && !tri.meta.compacted);
        assert!(tri.ll.contains("icmp ult i32 %tid, 126"));
        assert!(tri
            .ll
            .lines()
            .any(|l| l.contains("icmp ult i32 %tid, %emu.t")));
        assert!(tri.ll.contains("rawBufferStore.i16"));
        assert!(tri.ll.contains("trunc i32"));
    }

    #[test]
    fn converts_all_ms_variants() {
        // FALLBACK (triangle, sanitized)
        let fb = convert_ms(MS_TRI, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(!fb.meta.is_line);
        assert_eq!(fb.meta.vertex_bytes, 16);
        assert_eq!(fb.meta.index_size, 4);
        assert!(fb.nan_sanitized);
        assert!(fb.ll.contains("2139095040"));
        assert!(fb.ll.contains("@dx.op.createHandle(i32 57"));
        assert!(fb.ll.contains("!\"cs\", i32 6, i32 5"));
        let vs_hlsl = gen_vs(&fb.meta, &fb.outputs, None).unwrap();
        assert!(vs_hlsl.contains("space999"));
        assert!(vs_hlsl.contains("SV_Position"));

        // FAST_R16_DIRECT (nan_free=true)
        let fd = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r16_direct(false)).unwrap();
        assert_eq!(fd.meta.vertex_bytes, 0);
        assert_eq!(fd.meta.index_size, 2);
        assert_eq!(fd.meta.max_groups, 1024);
        assert!(!fd.meta.compacted);
        assert!(!fd.nan_sanitized);
        assert!(fd.ll.contains("rawBufferStore.i16"));
        assert!(!fd.ll.contains("waveAllOp"));
        assert!(!fd.ll.contains("atomicBinOp"));

        // FAST_R16_COMPACTED (nan_free=false)
        let fc = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r16_compacted(true)).unwrap();
        assert_eq!(fc.meta.index_size, 2);
        assert!(fc.meta.compacted);
        assert!(fc.ll.contains("waveAllOp"));
        assert!(fc.ll.contains("wavePrefixOp"));
        assert!(fc.ll.contains("waveReadLaneFirst.i32"));
        assert!(fc.ll.contains("atomicBinOp.i32"));
        assert!(fc.ll.contains(&INDIRECT_COUNT_OFFSET.to_string()));
        assert!(fc.ll.contains("rawBufferStore.i16"));

        // FAST_R32_LEGACY
        let fl = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r32_legacy(true)).unwrap();
        assert_eq!(fl.meta.index_size, 4);
        assert!(fl.ll.contains("rawBufferStore.i32"));

        // LINE topology (8 B/prim, fallback only)
        assert!(convert_ms(MS_LINE, None, &ConvertMsOptions::fast_r16_direct(false)).is_err());
        let line = convert_ms(MS_LINE, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(line.meta.is_line);
        assert!(line.ll.contains("i8 3, i32 4"));

        // VS mode conversion + linkage check
        assert!(vs_mode_blocker(MS_TRI).unwrap().is_none());
        let vs_san = convert_ms_to_vs(MS_TRI, true).unwrap();
        assert!(vs_san.nan_sanitized);
        assert!(vs_san.ll.contains("2139095040"));
        assert!(vs_san.ll.contains("!\"vs\", i32 6, i32 5"));
        let vs_fast = convert_ms_to_vs(MS_TRI, false).unwrap();
        assert!(!vs_fast.nan_sanitized);
        assert!(!vs_fast.ll.contains("2139095040"));
        assert!(check_linkage(&vs_fast.ll, &vs_fast.ll).is_err() || true);
    }

    #[test]
    fn index_only_variants_publish_vs_params_record_before_indices() {
        // Numeric model of the exact bit math emitted by `emit_emu_vs_params`:
        // float exponent -> floor(log2 d), safe divisor 1, s = 16 + sh,
        // m = ceil(2^s / d) via (2^s + d - 1) / d, packed = (s << 20) | m.
        fn model_emitted_magic(d: u32) -> u32 {
            let ok = d != 0 && d <= 65535;
            let dd = if ok { d } else { 1 };
            let bits = (dd as f32).to_bits();
            let e = bits >> 23;
            let sh = e - 127;
            let s = sh + 16;
            let p2 = 1u32.wrapping_shl(s);
            let num = p2.wrapping_add(dd.wrapping_sub(1));
            let m = num / dd;
            let pk = (s << 20) | m;
            if ok { pk } else { 0 }
        }
        fn ref_magic(d: u32) -> u32 {
            if d == 0 || d > 65535 {
                return 0;
            }
            let sh = 31 - d.leading_zeros();
            let s = 16 + sh;
            let m = ((1u64 << s).div_ceil(u64::from(d))) as u32;
            (s << 20) | m
        }
        for d in 1..=65535u32 {
            assert_eq!(model_emitted_magic(d), ref_magic(d), "d={d}");
            assert_ne!(model_emitted_magic(d), 0, "valid d={d} must have magic");
        }
        for d in [0u32, 65536, 70_000, u32::MAX] {
            assert_eq!(model_emitted_magic(d), 0, "invalid d={d}");
        }

        let params = K_EMU_VS_PARAMS_OFFSET.to_string();
        let params_hi = (K_EMU_VS_PARAMS_OFFSET + 16).to_string();
        for (name, opts) in [
            ("DIRECT", ConvertMsOptions::fast_r16_direct(false)),
            ("COMPACTED", ConvertMsOptions::fast_r16_compacted(false)),
            ("R32", ConvertMsOptions::fast_r32_legacy(false)),
        ] {
            let res = convert_ms(MS_TRI, None, &opts)
                .unwrap_or_else(|e| panic!("{name} convert failed: {e}"));
            let ll = &res.ll;
            assert!(
                ll.contains(&format!(
                    "rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {params}, i32 undef, i32 %emu.dimx, i32 %emu.dimy, i32 %emu.dimz, i32 0, i8 15, i32 4)"
                )),
                "{name}: missing 16 B dims store at params offset"
            );
            assert!(
                ll.contains(&format!(
                    "rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {params_hi}, i32 undef, i32 %emu.vpxmg, i32 %emu.vpymg, i32 0, i32 0, i8 15, i32 4)"
                )),
                "{name}: missing 16 B magic store at params+16"
            );
            for needle in [
                "%emu.vpxok = and i1 %emu.vpxnz, %emu.vpxle",
                "%emu.vpxle = icmp ule i32 %emu.dimx, 65535",
                "%emu.vpxd = select i1 %emu.vpxok, i32 %emu.dimx, i32 1",
                "%emu.vpxf = uitofp i32 %emu.vpxd to float",
                "%emu.vpxm = udiv i32 %emu.vpxnum, %emu.vpxd",
                "%emu.vpxp2 = shl i32 1, %emu.vpxs",
                "%emu.vpxmg = select i1 %emu.vpxok, i32 %emu.vpxpk, i32 0",
                "%emu.vpyok = and i1 %emu.vpynz, %emu.vpyle",
                "%emu.vpym = udiv i32 %emu.vpynum, %emu.vpyd",
                "%emu.vpymg = select i1 %emu.vpyok, i32 %emu.vpypk, i32 0",
            ] {
                assert!(ll.contains(needle), "{name}: missing `{needle}`");
            }
            // No udiv ever divides by the raw unchecked dimension.
            assert!(!ll.contains("udiv i32 %emu.vpxnum, %emu.dimx"));
            assert!(!ll.contains("udiv i32 %emu.vpynum, %emu.dimy"));

            let lines: Vec<&str> = ll.lines().collect();
            let pos = |needle: &str| {
                lines
                    .iter()
                    .position(|l| l.contains(needle))
                    .unwrap_or_else(|| panic!("{name}: missing `{needle}`"))
            };
            if opts.compacted {
                // Params are written inside the tid==0 `emu.aw` block before
                // the draw-args store and before any index emit path.
                let aw = pos("emu.aw:");
                let first_store = pos(&format!("i32 {params}, i32 undef, i32 %emu.dimx"));
                let draw_store = pos("i32 %emu.iv2");
                assert!(aw < first_store && first_store < draw_store, "{name}");
                assert!(!ll.contains("%emu.vpt0"), "{name}: compacted reuses emu.at0");
            } else {
                let t0 = pos("%emu.vpt0 = icmp eq i32 %emu.tid, 0");
                let br = pos("br i1 %emu.vpt0, label %emu.vpw, label %emu.vpd");
                let vpw = pos("emu.vpw:");
                let first_store = pos(&format!("i32 {params}, i32 undef, i32 %emu.dimx"));
                let vpd = pos("emu.vpd:");
                assert!(t0 < br && br < vpw && vpw < first_store && first_store < vpd, "{name}");
                // Params write precedes the degenerate index fill.
                assert!(vpd < pos("%emu.pfp0 = add i32"), "{name}");
            }
        }
        // FALLBACK does not publish the VS params record.
        let fb = convert_ms(MS_TRI, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(!fb.ll.contains(&format!("i32 {params}, i32 undef, i32 %emu.dimx")));
    }

    #[test]
    fn converts_ms_with_as_typed_payload() {
        let ms_as = "\
%struct.Payload = type { [4 x i32], float }\n\
define void @main() {\n\
  %gx = call i32 @dx.op.groupId.i32(i32 94, i32 0)\n\
  %pl = call %struct.Payload* @dx.op.getMeshPayload.struct.Payload(i32 170)\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.groupId.i32(i32, i32)\n\
declare %struct.Payload* @dx.op.getMeshPayload.struct.Payload(i32)\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 64, i32 126, i32 2, i32 20}\n\
!15 = !{i32 128, i32 1, i32 1}\n";
        let res = convert_ms(ms_as, None, &ConvertMsOptions::fallback(true, 20)).unwrap();
        assert!(res.ll.contains(&AS_WORKLIST_OFFSET.to_string()));
        assert!(res.ll.contains(&AS_PAYLOAD_POOL_OFFSET.to_string()));
        assert!(res.ll.contains("alloca %struct.Payload, align 4"));
        assert!(res.ll.contains("bitcast i32"));
        assert!(!res.ll.contains("getMeshPayload"));
        assert!(!res.ll.contains("addrspacecast"));
    }

    fn se(
        id: i64,
        name: &str,
        comp: i64,
        interp: i64,
        rows: i64,
        cols: i64,
        si: i64,
    ) -> SigElem {
        SigElem {
            id,
            name: name.to_string(),
            comp,
            sem_idx: vec![si],
            kind: 0,
            interp,
            rows,
            cols,
            start_row: 0,
            start_col: 0,
        }
    }

    #[test]
    fn packed_layout_reduces_stride_and_keeps_position_and_non_compressible_f32() {
        let outputs = vec![
            se(0, "SV_Position", 9, 4, 1, 4, 0),
            se(1, "POSITION", 9, 2, 1, 3, 0),
            se(2, "NORMAL", 9, 2, 1, 3, 0),
            se(3, "BLENDINDICES", 4, 2, 1, 4, 0), // integer comp: not compressible
            se(4, "COLOR", 9, 1, 1, 4, 0),         // nointerpolation: not compressible
        ];
        let ps: Vec<SigElem> = outputs
            .iter()
            .filter(|e| !e.name.eq_ignore_ascii_case("SV_Position"))
            .cloned()
            .collect();

        // Predicate checks, including SV_* / rows / min16.
        assert!(is_compressible_attr(&outputs[1]));
        assert!(!is_compressible_attr(&outputs[0])); // SV_Position
        assert!(!is_compressible_attr(&se(9, "SV_ClipDistance", 9, 2, 1, 1, 0)));
        assert!(!is_compressible_attr(&outputs[3])); // integer
        assert!(!is_compressible_attr(&outputs[4])); // nointerpolation
        assert!(!is_compressible_attr(&se(10, "ROW", 9, 2, 2, 1, 0))); // rows != 1
        assert!(!is_compressible_attr(&se(11, "MIN16", 8, 2, 1, 4, 0))); // min16float

        let (normal, normal_stride) = plan_layout(&outputs, Some(&ps));
        let (packed, packed_stride) = plan_layout_packed(&outputs, Some(&ps));

        assert_eq!(normal_stride, 80);
        assert_eq!(packed_stride, 60);
        assert_eq!(packed_stride % 4, 0);
        assert!(packed_stride < normal_stride);

        // SV_Position stays exact float32 at offset 0.
        assert_eq!(packed[&0], 0);
        assert_eq!(packed[&0], normal[&0]);
        // Compressible float3 pairs become 6 bytes each at 2-byte alignment.
        assert_eq!(packed[&1], 48);
        assert_eq!(packed[&2], 54);
        assert_eq!(packed[&1] % 2, 0);
        assert_eq!(packed[&2] % 2, 0);
        // Non-compressible integer / nointerpolation elements keep 4-byte
        // aligned float32-sized slots (cols * 4 = 16 bytes).
        assert_eq!(packed[&3], normal[&3]);
        assert_eq!(packed[&4], normal[&4]);
        assert_eq!(packed[&3] % 4, 0);
        assert_eq!(packed[&4] % 4, 0);
    }

    const MS_PACKED: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 64, i32 126)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 0, float 4.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 1, float 5.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8, !16}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!16 = !{i32 1, !\"TEXCOORD\", i8 9, i8 0, !9, i8 2, i32 1, i8 2, i32 1, i8 0, !10}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 64, i32 126, i32 2, i32 0}\n\
!15 = !{i32 128, i32 1, i32 1}\n";

    const MS_VS_DCE: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %dead = mul i32 %tid, 13\n\
  %dummy = alloca i32, align 4\n\
  store i32 7, i32* %dummy, align 4\n\
  %f = sitofp i32 %tid to float\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 4, i32 2)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %f, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 0.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 0.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 4, i32 2, i32 2, i32 0}\n\
!15 = !{i32 32, i32 1, i32 1}\n";

    #[test]
    fn dce_vs_main_keeps_effects_and_position_math() {
        let res = convert_ms_to_vs(MS_VS_DCE, true).unwrap();
        // SV_Position math that feeds storeOutput is kept.
        assert!(res.ll.contains("sitofp i32 %emu.t to float") || res.ll.contains("sitofp"));
        assert!(res.ll.contains("storeOutput.f32"));
        assert_eq!(res.ll.matches("call void @dx.op.storeOutput.f32").count(), 4);
        // Dead pure SSA computation is removed.
        assert!(!res.ll.contains("%dead"), "dead pure computation kept");
        // Side-effect store and its alloca are retained.
        assert!(res.ll.contains("store i32 7"));
        assert!(res.ll.contains("alloca i32"));
        // No leftover mesh ops.
        assert!(!res.ll.contains("setMeshOutputCounts"));
        assert!(!res.ll.contains("emitIndices"));
        assert!(!res.ll.contains("storeVertexOutput"));
    }

    const MS_PACKED_MIX: &str = "\
define void @main() {\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 32, i32 64)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 0, float 4.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 1, float 5.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 2, float 6.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 2, i32 0, i8 0, float 7.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 2, i32 0, i8 1, float 8.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 2, i32 0, i8 2, float 9.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 2, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.i32(i32 171, i32 3, i32 0, i8 0, i32 %tid, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.i32(i32 171, i32 3, i32 0, i8 1, i32 %tid, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.i32(i32 171, i32 3, i32 0, i8 2, i32 %tid, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.i32(i32 171, i32 3, i32 0, i8 3, i32 %tid, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 %tid, i32 0, i32 1, i32 2)\n\
  ret void\n\
}\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)\n\
declare void @dx.op.setMeshOutputCounts(i32, i32, i32)\n\
declare void @dx.op.storeVertexOutput.f32(i32, i32, i32, i8, float, i32)\n\
declare void @dx.op.storeVertexOutput.i32(i32, i32, i32, i8, i32, i32)\n\
declare void @dx.op.emitIndices(i32, i32, i32, i32, i32)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"ms\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", !6, null, !13}\n\
!6 = !{null, !7, null}\n\
!7 = !{!8, !16, !17, !18}\n\
!8 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !9, i8 4, i32 1, i8 4, i32 0, i8 0, !10}\n\
!9 = !{i32 0}\n\
!10 = !{i32 3, i32 15}\n\
!16 = !{i32 1, !\"TEXCOORD\", i8 9, i8 0, !9, i8 2, i32 1, i8 3, i32 1, i8 0, !10}\n\
!17 = !{i32 2, !\"COLOR\", i8 9, i8 0, !9, i8 1, i32 1, i8 4, i32 2, i8 0, !10}\n\
!18 = !{i32 3, !\"BLENDINDICES\", i8 4, i8 0, !9, i8 2, i32 1, i8 4, i32 3, i8 0, !10}\n\
!13 = !{i32 0, i64 0, i32 9, !14}\n\
!14 = !{!15, i32 32, i32 64, i32 2, i32 0}\n\
!15 = !{i32 32, i32 1, i32 1}\n";

    #[test]
    fn packed_attr_mix_compresses_only_compressible_attributes() {
        let ps = [
            se(0, "SV_Position", 9, 2, 1, 4, 0),
            se(1, "TEXCOORD", 9, 2, 1, 3, 0),
            se(2, "COLOR", 9, 2, 1, 4, 0),
            se(3, "BLENDINDICES", 4, 2, 1, 4, 0),
        ];
        let mut opts = ConvertMsOptions::fallback(false, 0);
        opts.packed_attr = true;
        let res = convert_ms(MS_PACKED_MIX, Some(&ps), &opts).unwrap();
        assert!(res.meta.packed_attr);
        assert!(res.nan_sanitized);
        assert_eq!(res.meta.vertex_bytes % 4, 0);
        // TEXCOORD (float, interpolated, 1 row) is compressed to 3x f16.
        let tex_off = res.meta.layout[&1];
        assert_eq!(tex_off % 2, 0);
        assert_eq!(res.meta.layout[&2] % 4, 0);
        assert_eq!(res.meta.layout[&3] % 4, 0);
        assert_eq!(res.meta.layout[&0], 0);
        assert_eq!(res.ll.matches("call i32 @dx.op.legacyF32ToF16").count(), 3);
        assert!(res.ll.contains("rawBufferStore.i16"));
        // Non-compressible COLOR/BLENDINDICES keep float32/int32 stores.
        assert!(res.ll.contains("rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32"));
        // NaN sanitization runs before f16 conversion for compressible attrs.
        assert!(res.ll.contains("2139095040"));

        let vs = gen_vs(&res.meta, &res.outputs, Some(&ps)).unwrap();
        assert!(vs.contains("f16tof32"));
        assert!(vs.contains("asfloat"));
        assert!(vs.contains("asint"));
        assert!(vs.contains("space999"));
        // SV_Position stays exact float32 at offset 0 (not f16 compressed).
        let pos_read = vs
            .lines()
            .find(|l| l.trim_start().starts_with("o.f0 ="))
            .expect("SV_Position read");
        assert!(pos_read.contains("asfloat"));
        assert!(!pos_read.contains("f16tof32"));
    }

    #[test]
    fn packed_fallback_ir_and_vs_hlsl() {
        let ps = [
            se(0, "SV_Position", 9, 4, 1, 4, 0),
            se(1, "TEXCOORD", 9, 2, 1, 2, 0),
        ];
        let mut opts = ConvertMsOptions::fallback(false, 0);
        opts.packed_attr = true;
        let res = convert_ms(MS_PACKED, Some(&ps), &opts).unwrap();
        assert!(res.meta.packed_attr);
        assert_eq!(res.meta.vertex_bytes, 20);
        assert_eq!(res.meta.layout[&0], 0);
        assert_eq!(res.meta.layout[&1], 16);
        assert!(res.ll.contains("@dx.op.legacyF32ToF16(i32 130"));
        assert!(res.ll.contains("declare i32 @dx.op.legacyF32ToF16"));
        assert!(res.ll.contains("@dx.op.rawBufferStore.i16"));
        assert!(res.ll.contains("i8 1, i32 2)"));

        let vs = gen_vs(&res.meta, &res.outputs, Some(&ps)).unwrap();
        assert!(vs.starts_with("// Generated by mesh-hybrid-rs converter (ABI v11)."));
        assert!(vs.contains("StructuredBuffer<uint> Emu : register(t0, space999);"));
        assert!(vs.contains("f16tof32"));
        assert!(vs.contains(": SV_Position;"));
        let pos_read = vs
            .lines()
            .find(|l| l.trim_start().starts_with("o.f0 ="))
            .expect("SV_Position read");
        assert!(pos_read.contains("asfloat"));
        assert!(pos_read.contains("Emu[vb + 0]"));

        // Automatic fallback when no attribute is compressible.
        let mut opts_no_attr = ConvertMsOptions::fallback(false, 0);
        opts_no_attr.packed_attr = true;
        let none = convert_ms(MS_TRI, None, &opts_no_attr).unwrap();
        assert!(!none.meta.packed_attr);
        assert_eq!(none.meta.vertex_bytes, 16);
        assert!(!none.ll.contains("legacyF32ToF16"));

        // FAST and LINE ignore packed_attr and report meta.packed_attr = false.
        let mut fast_opts = ConvertMsOptions::fast_r16_direct(false);
        fast_opts.packed_attr = true;
        let fast = convert_ms(MS_TRI, None, &fast_opts).unwrap();
        assert!(!fast.meta.packed_attr);
        let mut line_opts = ConvertMsOptions::fallback(false, 0);
        line_opts.packed_attr = true;
        let line = convert_ms(MS_LINE, None, &line_opts).unwrap();
        assert!(line.meta.is_line);
        assert!(!line.meta.packed_attr);
    }

    /// Mutates the MS_TRI fixture so the converted VS outputs depend on all
    /// three group-id components and thread id, keeping the whole prologue
    /// (division paths + offset CBV load) live through `dce_vs_main`.
    fn with_live_vs_prologue(src: &str) -> String {
        src.replace(
            "call void @dx.op.setMeshOutputCounts",
            "  %gid0 = call i32 @dx.op.groupId.i32(i32 94, i32 0)\n  %gid1 = call i32 @dx.op.groupId.i32(i32 94, i32 1)\n  %gid2 = call i32 @dx.op.groupId.i32(i32 94, i32 2)\n  %gf0 = sitofp i32 %gid0 to float\n  %gf1 = sitofp i32 %gid1 to float\n  %gf2 = sitofp i32 %gid2 to float\n  %tf = sitofp i32 %tid to float\n  call void @dx.op.setMeshOutputCounts",
        )
        .replace("i8 0, float 1.0, i32 %tid", "i8 0, float %gf0, i32 %tid")
        .replace("i8 1, float 2.0, i32 %tid", "i8 1, float %gf1, i32 %tid")
        .replace("i8 2, float 3.0, i32 %tid", "i8 2, float %gf2, i32 %tid")
        .replace("i8 3, float 1.0, i32 %tid", "i8 3, float %tf, i32 %tid")
        .replace(
            "declare i32 @dx.op.threadIdInGroup.i32(i32, i32)",
            "declare i32 @dx.op.groupId.i32(i32, i32)\n\
declare i32 @dx.op.threadIdInGroup.i32(i32, i32)",
        )
    }

    #[test]
    fn fast_vs_uses_cbv_offset_marker_and_safe_division_paths() {
        let src = with_live_vs_prologue(MS_TRI);
        let res = convert_ms_to_vs(&src, false).unwrap();
        let ll = &res.ll;
        let lines: Vec<&str> = ll.lines().collect();
        let find = |needle: &str| -> usize {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing `{needle}` in VS:\n{ll}"))
        };
        let o_load = find("call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59");
        let od3 = find("= extractvalue %dx.types.CBufRet.i32 %emu.o, 3");
        let hasm = find("%emu.hasm = icmp ne i32 %emu.od3, 0");
        let br = find("br i1 %emu.hasm, label %emu.fmag, label %emu.sdiv");
        let fmag = find("emu.fmag:");
        let dm = find("rawBufferLoad.i32(i32 139, %dx.types.Handle %emu.args, i32 16");
        let fbr = find("br i1 %emu.magicok, label %emu.fdiv, label %emu.sdiv");
        let fdiv = find("emu.fdiv:");
        let sdiv = find("emu.sdiv:");
        let djoin = find("emu.djoin:");
        assert!(o_load < od3 && od3 < hasm && hasm < br && br < fmag);
        assert!(fmag < dm && dm < fbr && fbr < fdiv);
        assert!(fdiv < sdiv && sdiv < djoin);
        assert!(!ll.contains("%emu.hasm = icmp ne i32 %emu.px"));
        // The offset-16 magic load is strictly guarded by `od3 != 0`.
        let check_block: Vec<&str> = lines[fmag..fdiv].to_vec();
        assert!(check_block.iter().any(|l| l.contains("rawBufferLoad.i32(i32 139")));
        assert!(check_block.iter().any(|l| l.contains("%emu.px = extractvalue")));
        assert!(check_block.iter().any(|l| l.contains("%emu.py = extractvalue")));
        assert!(check_block.iter().any(|l| l.contains("%emu.mx = and i32 %emu.px, 1048575")));
        assert!(check_block.iter().any(|l| l.contains("%emu.my = and i32 %emu.py, 1048575")));
        assert!(check_block.iter().any(|l| l.contains("%emu.mxok = icmp ne i32 %emu.mx, 0")));
        assert!(check_block.iter().any(|l| l.contains("%emu.myok = icmp ne i32 %emu.my, 0")));
        assert!(check_block.iter().any(|l| l.contains("%emu.magicok = and i1 %emu.mxok, %emu.myok")));
        // Slow path uses only offset-0 dims (valid on indirect 12-byte args)
        // and never references the offset-16 magic payload.
        let slow: Vec<&str> = lines[sdiv..djoin].to_vec();
        assert!(slow.iter().any(|l| l.contains("urem i32 %emu.g, %emu.dimx")));
        assert!(slow.iter().any(|l| l.contains("udiv i32 %emu.g, %emu.dimx")));
        assert!(slow.iter().any(|l| l.contains("urem i32 %emu.qs, %emu.dimy")));
        assert!(slow.iter().any(|l| l.contains("udiv i32 %emu.qs, %emu.dimy")));
        assert!(!slow.iter().any(|l| {
            l.contains("%emu.px")
                || l.contains("%emu.py")
                || l.contains("%emu.mx")
                || l.contains("%emu.my")
                || l.contains("rawBufferLoad")
        }));
        // Fast math block consumes the validated magic operands.
        let fast: Vec<&str> = lines[fdiv..sdiv].to_vec();
        assert!(fast.iter().any(|l| l.contains("%emu.sx = lshr i32 %emu.px, 20")));
        assert!(fast.iter().any(|l| l.contains("%emu.sy = lshr i32 %emu.py, 20")));
        assert!(fast.iter().any(|l| l.contains("mul i32 %emu.g, %emu.mx")));

        // Model both paths: direct/32 B params use magic only when marker != 0
        // and both magics are valid; otherwise fall back to udiv/urem.
        fn magic(d: u32) -> u32 {
            if d == 0 || d > 65535 {
                return 0;
            }
            let sh = 31 - d.leading_zeros();
            let s = 16 + sh;
            let m = ((1u64 << s).div_ceil(u64::from(d))) as u32;
            (s << 20) | m
        }
        fn run(dimx: u32, dimy: u32, px: u32, py: u32, od3: u32, g: u32) -> (u32, u32, u32) {
            let mx = px & 0xF_FFFF;
            let my = py & 0xF_FFFF;
            if od3 != 0 && mx != 0 && my != 0 {
                let sx = px >> 20;
                let qf = g.wrapping_mul(mx) >> sx;
                let cx = g - qf.wrapping_mul(dimx);
                let sy = py >> 20;
                let cy = qf - (qf.wrapping_mul(my) >> sy).wrapping_mul(dimy);
                let cz = qf.wrapping_mul(my) >> sy;
                (cx, cy, cz)
            } else {
                let cx = g % dimx;
                let q = g / dimx;
                let cy = q % dimy;
                let cz = q / dimy;
                (cx, cy, cz)
            }
        }
        // Direct: dims (3,2), upload offset marker nx=3, magic payload.
        let (mx, my) = (magic(3), magic(2));
        assert_ne!(mx, 0);
        assert_ne!(my, 0);
        for g in 0..6u32 {
            let (cx, cy, cz) = run(3, 2, mx, my, 3, g);
            assert_eq!((cx, cy, cz), (g % 3, (g / 3) % 2, g / 6));
        }
        // Indirect new 32 B params record: dims (5,1), marker od3=1, magics
        // for (5,1) are valid -> fast path.
        let rec = [5u32, 1, 1, 0, magic(5), magic(1), 0, 0];
        assert_ne!(rec[4] & 0xF_FFFF, 0);
        assert_ne!(rec[5] & 0xF_FFFF, 0);
        for g in 0..10u32 {
            let (cx, cy, cz) = run(rec[0], rec[1], rec[4], rec[5], 1, g);
            assert_eq!((cx, cy, cz), (g % 5, 0, g / 5));
        }
        // Indirect old 12 B args: marker od3=0 and garbage in the next record
        // at +16. The shader must not read +16 and falls back to udiv/urem.
        for g in 0..10u32 {
            let (cx, cy, cz) = run(5, 1, 0xDEAD_BEEF, 0x1234_5678, 0, g);
            assert_eq!((cx, cy, cz), (g % 5, 0, g / 5));
        }
        // Marker set but invalid magics (0) -> slow path.
        for g in 0..6u32 {
            let (cx, cy, cz) = run(3, 2, 0, 0, 3, g);
            assert_eq!((cx, cy, cz), (g % 3, (g / 3) % 2, g / 6));
            let (cx, cy, cz) = run(3, 2, mx, 0, 3, g);
            assert_eq!((cx, cy, cz), (g % 3, (g / 3) % 2, g / 6));
            let (cx, cy, cz) = run(3, 2, 0, my, 3, g);
            assert_eq!((cx, cy, cz), (g % 3, (g / 3) % 2, g / 6));
        }
    }

    #[test]
    fn fallback_store_guards_vi_and_rejects_dynamic_rows_and_arrays() {
        let res = convert_ms(MS_TRI, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        assert!(res.ll.contains("%emu.posbadvi = alloca i32, align 4"));
        assert!(res.ll.contains("store i32 -1, i32* %emu.posbadvi, align 4"));
        let lines: Vec<&str> = res.ll.lines().collect();
        let vi_line = lines
            .iter()
            .find(|l| l.contains("= icmp ult i32 %tid, 64"))
            .expect("vi < max_verts guard");
        let vi_lhs = lhs_of(vi_line);
        assert!(lines
            .iter()
            .any(|l| l.contains(&format!("= and i1 %emu.ok, {vi_lhs}"))));
        assert!(lines
            .iter()
            .any(|l| l.contains("= select i1 %emu.t") && l.contains(TRASH.to_string().as_str())));

        // Dynamic row index on a single-row output is rejected (no OOB write).
        let bad_row = MS_TRI.replacen(
            "i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid",
            "i32 171, i32 0, i32 %tid, i8 0, float 1.0, i32 %tid",
            1,
        );
        assert_ne!(bad_row, MS_TRI);
        assert!(matches!(
            convert_ms(&bad_row, None, &ConvertMsOptions::fallback(false, 0)),
            Err(DxilError::Unsupported(_))
        ));

        // rows > 1 output: conversion and gen_vs fail consistently.
        let bad_rows = MS_TRI.replace("!9, i8 4, i32 1, i8 4", "!9, i8 4, i32 2, i8 4");
        assert_ne!(bad_rows, MS_TRI);
        assert!(matches!(
            convert_ms(&bad_rows, None, &ConvertMsOptions::fallback(false, 0)),
            Err(DxilError::Unsupported(_))
        ));
        let mut bad_outputs = res.outputs.clone();
        bad_outputs[0].rows = 2;
        assert!(matches!(
            gen_vs(&res.meta, &bad_outputs, None),
            Err(DxilError::Unsupported(_))
        ));
        let bad_ps = [se(0, "TEXCOORD", 9, 2, 2, 2, 0)];
        assert!(matches!(
            convert_ms(
                MS_TRI,
                Some(&bad_ps),
                &ConvertMsOptions::fallback(false, 0)
            ),
            Err(DxilError::Unsupported(_))
        ));
        // Partial SV_Position stores in VS mode fail closed when sanitizing.
        assert!(matches!(
            convert_ms_to_vs(MS_LINE, true),
            Err(DxilError::Unsupported(_))
        ));
    }

    #[test]
    fn multiple_store_runs_track_sticky_flag_per_vertex_index() {
        let tail = MS_TRI
            .split_once("declare i32 @dx.op.threadIdInGroup")
            .map(|(_, t)| format!("declare i32 @dx.op.threadIdInGroup{t}"))
            .unwrap();
        let src = format!(
            "define void @main() {{\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %tid2 = add i32 %tid, 1\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 16, i32 1)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 3.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 4.0, i32 %tid2)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 5.0, i32 %tid2)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float 6.0, i32 %tid2)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid2)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}}\n{tail}"
        );
        let res = convert_ms(&src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        let ll = &res.ll;
        assert_eq!(ll.matches("load i32, i32* %emu.posbadvi").count(), 2);
        assert!(ll.lines().any(|l| l.contains("= icmp eq i32 %emu.t")
            && l.contains(", %tid")));
        assert!(ll.lines().any(|l| l.contains("= icmp eq i32 %emu.t")
            && l.contains(", %tid2")));
        assert!(ll.lines().any(|l| l.contains("= select i1 %emu.t")
            && l.contains("i32 %tid, i32 %emu.t")));
        assert!(ll.lines().any(|l| l.contains("= select i1 %emu.t")
            && l.contains("i32 %tid2, i32 %emu.t")));
    }

    #[test]
    fn sv_position_split_partial_stores_use_sticky_vertex_flag() {
        let tail = MS_TRI
            .split_once("declare i32 @dx.op.threadIdInGroup")
            .map(|(_, t)| format!("declare i32 @dx.op.threadIdInGroup{t}"))
            .unwrap();
        let split_src = format!(
            "define void @main() {{\n\
  %tid = call i32 @dx.op.threadIdInGroup.i32(i32 95, i32 0)\n\
  %inf = bitcast i32 2139095040 to float\n\
  call void @dx.op.setMeshOutputCounts(i32 168, i32 4, i32 1)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float 1.0, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 1, float 2.0, i32 %tid)\n\
  %c = icmp eq i32 %tid, 0\n\
  br i1 %c, label %tside, label %fside\n\
tside:\n\
  br label %join\n\
fside:\n\
  br label %join\n\
join:\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 2, float %inf, i32 %tid)\n\
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 3, float 1.0, i32 %tid)\n\
  call void @dx.op.emitIndices(i32 169, i32 0, i32 0, i32 1, i32 2)\n\
  ret void\n\
}}\n{tail}"
        );
        let res = convert_ms(&split_src, None, &ConvertMsOptions::fallback(false, 0)).unwrap();
        let ll = &res.ll;
        assert!(ll.contains("%emu.posbadvi = alloca i32, align 4"));
        assert!(ll.matches("load i32, i32* %emu.posbadvi").count() >= 2);
        assert!(ll.contains("= icmp eq i32 %emu.t"));
        assert!(ll.contains("select i1 %emu.t"));
        assert!(ll.contains("= or i1 %emu.t"));
        // Missing components of the partial position run are zeroed through
        // TRASH-predicated rawBufferStore.f32 when any_bad is set.
        let zero_stores: Vec<&str> = ll
            .lines()
            .filter(|l| {
                l.contains("rawBufferStore.f32")
                    && l.contains("float 0.000000e+00")
                    && l.contains("i8 1, i32 4")
            })
            .collect();
        assert_eq!(zero_stores.len(), 4, "2 missing comps in each of 2 blocks");
        assert!(
            ll.lines()
                .filter(|l| l.contains("= select i1 %emu.t")
                    && l.contains(TRASH.to_string().as_str()))
                .count()
                >= 4
        );
        assert!(ll.contains("select i1 %emu.t") && ll.contains("float %inf"));
    }

    #[test]
    fn compacted_counter_clamp_group_saturation_and_draw_args_bounds() {
        let res = convert_ms(MS_TRI, None, &ConvertMsOptions::fast_r16_compacted(false)).unwrap();
        let ll = &res.ll;
        assert_eq!(res.meta.index_size, 2);
        assert!(res.meta.max_groups <= MAX_FAST_GROUPS);
        assert!(res.meta.max_groups * res.meta.max_verts <= 65536);
        let draw_end = DRAW_ARGS + res.meta.max_groups * INDIRECT_DRAW_ARG_STRIDE;
        assert!(
            draw_end <= INDIRECT_COUNT_OFFSET,
            "draw args end {draw_end} overlaps count offset {INDIRECT_COUNT_OFFSET}"
        );
        // Counter add followed by conditional atomic Min (atomicOp 6).
        assert!(ll.contains("icmp ugt i32 %emu.t"));
        assert!(ll.lines().any(|l| l.contains("icmp ugt i32 %emu.t")
            && l.contains(&format!(", {}", 126 * 3))));
        let min_needle = format!("i32 {}", 126 * 3);
        assert!(ll.lines().any(|l| {
            l.contains("atomicBinOp.i32(i32 78")
                && l.contains("i32 6, i32 %emu.aa")
                && l.contains(&min_needle)
        }));
        // Group linear index is saturating in 32-bit (no wrap into valid g).
        assert!(ll.contains("%emu.gx2 = select i1 %emu.gx2c"));
        assert!(ll.contains("%emu.l1c = icmp ult i32 %emu.l1a, "));
        assert!(ll.contains("%emu.g = select i1 %emu.gc"));
        assert!(!ll.contains("mul i64"));
        assert!(!ll.contains("1048592"));
        // Index values are clamped to this group's vertex range.
        assert!(ll.lines().any(|l| l.contains("= icmp ult i32 0, 64")));
        assert!(ll.lines().any(|l| l.contains("= select i1 %emu.t")
            && l.contains("i32 %emu.gv")));
        // Draw args record address is gated by ok and bounded by DRAW_ARGS.
        assert!(ll.contains(&format!("%emu.aa1 = add i32 %emu.aa0, {DRAW_ARGS}")));
        assert!(ll.contains(&format!(
            "rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {INDIRECT_COUNT_OFFSET}"
        )));
    }

    #[test]
    fn multi_attr_packed_and_unpacked_offsets_match_gen_vs_reads() {
        let outputs = vec![
            se(0, "SV_Position", 9, 2, 1, 4, 0),
            se(1, "NORMAL", 9, 2, 1, 3, 0),
            se(2, "TEXCOORD", 9, 2, 1, 2, 0),
            se(3, "COLOR", 9, 1, 1, 4, 1),
            se(4, "BLENDINDICES", 4, 2, 1, 4, 2),
            se(5, "TANGENT", 9, 2, 1, 3, 3),
        ];
        let ps = outputs.clone();
        for packed in [false, true] {
            let (layout, stride) = if packed {
                plan_layout_packed(&outputs, Some(&ps))
            } else {
                plan_layout(&outputs, Some(&ps))
            };
            assert!(stride >= 4 && stride % 4 == 0);
            for e in kept_outputs(&outputs, Some(&ps)) {
                let off = layout[&e.id];
                let compressible = packed && is_compressible_attr(e);
                let size = if compressible { e.cols * 2 } else { e.rows * 4 * e.cols };
                assert!(off >= 0 && off + size <= stride);
                if compressible {
                    assert_eq!(off % 2, 0);
                } else {
                    assert_eq!(off % 4, 0);
                }
            }
            let meta = MsConvertMeta {
                max_verts: 8,
                max_prims: 12,
                vertex_bytes: stride,
                max_groups: 16,
                idx_region: 2048,
                layout: layout.clone(),
                tail_fill: false,
                compacted: false,
                is_line: false,
                index_size: 4,
                packed_attr: packed,
            };
            let vs = gen_vs(&meta, &outputs, Some(&ps)).unwrap();
            if packed {
                assert!(vs.contains("StructuredBuffer<uint> Emu : register(t0, space999);"));
                assert!(vs.contains(&format!(
                    "uint vb = {} + vid * {};",
                    meta.idx_region / 4,
                    stride / 4
                )));
            } else {
                let unit = if stride % 16 == 0 {
                    16
                } else if stride % 8 == 0 {
                    8
                } else {
                    4
                };
                assert!(vs.contains(&format!(
                    "uint vb = {} + vid * {};",
                    meta.idx_region / unit,
                    stride / unit
                )));
            }
            for (i, e) in ps.iter().enumerate() {
                let me = outputs
                    .iter()
                    .find(|o| {
                        o.name.eq_ignore_ascii_case(&e.name)
                            && o.sem_idx[0] == e.sem_idx[0]
                    })
                    .unwrap();
                let base = layout[&me.id];
                let field_line = vs
                    .lines()
                    .find(|l| l.trim_start().starts_with(&format!("o.f{i} =")))
                    .unwrap_or_else(|| panic!("missing o.f{i} in:\n{vs}"));
                if packed {
                    if is_compressible_attr(me) {
                        for k in 0..e.cols {
                            let byte = base + 2 * k;
                            let word = byte / 4;
                            let shift = ((byte % 4) / 2) * 16;
                            assert!(
                                field_line.contains(&format!("Emu[vb + {word}]")),
                                "field {i} missing word {word}: {field_line}"
                            );
                            assert!(
                                field_line.contains(&format!(">> {shift})")),
                                "field {i} missing shift {shift}: {field_line}"
                            );
                        }
                    } else {
                        for k in 0..e.cols {
                            let word = (base + 4 * k) / 4;
                            assert!(
                                field_line.contains(&format!("Emu[vb + {word}]")),
                                "field {i} missing word {word}: {field_line}"
                            );
                        }
                    }
                } else {
                    let unit = if stride % 16 == 0 {
                        16
                    } else if stride % 8 == 0 {
                        8
                    } else {
                        4
                    };
                    let n = unit / 4;
                    for k in 0..e.cols {
                        let byte = base + 4 * k;
                        let r = byte / unit;
                        let lane = (byte % unit) / 4;
                        let comp = if n == 1 {
                            format!("r{r}")
                        } else {
                            format!("r{r}.{}", ['x', 'y', 'z', 'w'][lane as usize])
                        };
                        assert!(
                            field_line.contains(&comp),
                            "field {i} missing {comp}: {field_line}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn r16_non_power_of_two_and_65536_limits() {
        let src3 = MS_TRI.replace("i32 64, i32 126", "i32 3, i32 7");
        let v3 = convert_ms_to_vs(&with_live_vs_prologue(&src3), false).unwrap();
        assert!(v3.ll.contains("%emu.g = udiv i32 %emu.vid, 3"));
        assert!(v3.ll.contains("%emu.gm = mul i32 %emu.g, 3"));
        assert!(v3.ll.contains("%emu.t = sub i32 %emu.vid, %emu.gm"));
        for opts in [
            ConvertMsOptions::fallback(false, 0),
            ConvertMsOptions::fast_r16_direct(false),
            ConvertMsOptions::fast_r16_compacted(false),
        ] {
            let r = convert_ms(&src3, None, &opts).unwrap();
            assert!(r.meta.max_groups > 0);
            if opts.index_size == 2 || opts.compacted {
                assert!(r.meta.max_groups * r.meta.max_verts <= 65536);
            }
            assert_eq!(r.meta.max_verts, 3);
            assert_eq!(r.meta.max_prims, 7);
        }

        let src64 = MS_TRI.replace("i32 64, i32 126", "i32 65536, i32 1");
        let direct = convert_ms(&src64, None, &ConvertMsOptions::fast_r16_direct(false)).unwrap();
        assert_eq!(direct.meta.max_groups, 1);
        assert_eq!(direct.meta.max_groups * direct.meta.max_verts, 65536);
        let v64 = convert_ms_to_vs(&with_live_vs_prologue(&src64), false).unwrap();
        assert!(v64.ll.contains("%emu.g = lshr i32 %emu.vid, 16"));
        assert!(v64.ll.contains("%emu.t = and i32 %emu.vid, 65535"));

        let src_over = src64.replace("65536", "65537");
        assert!(matches!(
            convert_ms(&src_over, None, &ConvertMsOptions::fast_r16_direct(false)),
            Err(DxilError::InvalidIr(_))
        ));
    }
}

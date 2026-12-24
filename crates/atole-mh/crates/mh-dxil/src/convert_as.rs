//! Amplification Shader (`as_6_x`) -> Compute Shader (`cs_6_x`) lowering.
//!
//! Direct safe-Rust port of `ConvertAs` in
//! `refs/mesh-hybrid-cpp/src/dxil/llvm_ir.cpp`. Uses typed per-field payload
//! copying without TGSM/alloca pointer bitcasts and targets the ABI 11 scratch
//! layout in `space 999` (`AS_HEADER_OFFSET`, `AS_WORKLIST_OFFSET`,
//! `AS_PAYLOAD_POOL_OFFSET`).

use crate::ir::{
    attr_group, collect_payload_fields, disassemble_dxbc_to_ll, drop_unused_decls, ensure_decl,
    ensure_type, entry_fn_name, entry_info_of, format_gep_indices, lower_native16, md_items,
    md_ref, parse_int, shader_kind_of, strip_debug_info, IrModule, PayloadField,
    AS_DISPATCH_ARGS_OFFSET, AS_HEADER_OFFSET, AS_MAX_PAYLOAD_BYTES, AS_MAX_WORKLIST_ENTRIES,
    AS_PAYLOAD_POOL_BYTES, AS_PAYLOAD_POOL_OFFSET, AS_WORKLIST_OFFSET, EMU_SPACE,
};
use crate::DxilError;

#[derive(Clone, Debug)]
pub struct AsConvertResult {
    pub ll: String,
    pub payload_bytes: u32,
    pub ntx: i64,
    pub nty: i64,
    pub ntz: i64,
}

fn parse_dispatch_mesh(code: &str) -> Option<(String, String, String, String)> {
    let t = code.trim();
    let rest = t.strip_prefix("call void @dx.op.dispatchMesh.")?;
    let (_suffix, args_rest) = rest.split_once('(')?;
    let args = args_rest.strip_suffix(')')?;
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() != 5 || parts[0] != "i32 173" {
        return None;
    }
    let mx = parts[1].strip_prefix("i32 ")?.trim().to_string();
    let my = parts[2].strip_prefix("i32 ")?.trim().to_string();
    let mz = parts[3].strip_prefix("i32 ")?.trim().to_string();
    let payload_arg = parts[4].to_string();
    Some((mx, my, mz, payload_arg))
}

/// Converts a DXBC-wrapped `as_6_x` amplification shader to `cs_6_x` LLVM 3.7 IR text.
pub fn convert_as_from_dxbc(
    as_dxbc: &[u8],
    max_ms_groups: i64,
) -> Result<AsConvertResult, DxilError> {
    let raw_ll = disassemble_dxbc_to_ll(as_dxbc)?;
    let lowered = lower_native16(&raw_ll)?;
    convert_as(&lowered, max_ms_groups)
}

/// Exact port of `refs/mesh-hybrid-cpp/src/dxil/llvm_ir.cpp::ConvertAs`.
pub fn convert_as(as_ll_raw: &str, max_ms_groups: i64) -> Result<AsConvertResult, DxilError> {
    let as_ll = strip_debug_info(as_ll_raw);
    let mut m = IrModule::parse(&as_ll);
    let sk = shader_kind_of(&m)?;
    if sk.kind != "as" {
        return Err(DxilError::InvalidIr(format!(
            "not an amplification shader ({})",
            sk.kind
        )));
    }
    if sk.major < 6 || (sk.major == 6 && sk.minor < 5) {
        return Err(DxilError::Unsupported(
            "amplification shaders below SM 6.5 not supported".into(),
        ));
    }
    let legacy_handles = sk.major < 6 || (sk.major == 6 && sk.minor < 6);

    let mut ei = entry_info_of(&m)?;
    let props_ref =
        md_ref(&ei.eitems[4]).ok_or_else(|| DxilError::InvalidIr("AS: no shader flags".into()))?;
    let props = md_items(m.md_at(props_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("AS: no shader flags".into()))?;

    let mut as_state = None;
    let mut flags = 0i64;
    let mut other_props = Vec::new();
    let mut i = 0;
    while i + 1 < props.len() {
        let t = parse_int(&props[i])?;
        if t == 10 {
            let r = md_ref(&props[i + 1]).ok_or_else(|| {
                DxilError::InvalidIr("AS: invalid amplification state reference".into())
            })?;
            let st = md_items(m.md_at(r)?)?.ok_or_else(|| {
                DxilError::InvalidIr("AS: invalid amplification state tuple".into())
            })?;
            as_state = Some(st);
        } else if t == 0 {
            flags = parse_int(&props[i + 1])?;
        } else {
            other_props.push(props[i].clone());
            other_props.push(props[i + 1].clone());
        }
        i += 2;
    }
    let st = as_state
        .filter(|s| s.len() >= 2)
        .ok_or_else(|| DxilError::InvalidIr("AS: amplification shader state incomplete".into()))?;
    let payload_bytes = parse_int(&st[1])?;
    if !(0..=AS_MAX_PAYLOAD_BYTES).contains(&payload_bytes) {
        return Err(DxilError::PayloadOutOfRange {
            actual: payload_bytes,
            max: AS_MAX_PAYLOAD_BYTES as u32,
        });
    }
    let payload_dwords = (payload_bytes + 3) / 4;
    let payload_stride = if payload_bytes > 0 {
        (payload_bytes + 15) & !15
    } else {
        16
    };
    let max_payload_slots = AS_PAYLOAD_POOL_BYTES / payload_stride;

    let mut capped_ms_groups = max_ms_groups;
    if capped_ms_groups <= 0 || capped_ms_groups > 65535 {
        capped_ms_groups = 65535;
    }
    if capped_ms_groups > AS_MAX_WORKLIST_ENTRIES {
        capped_ms_groups = AS_MAX_WORKLIST_ENTRIES;
    }

    let dims_ref = md_ref(&st[0])
        .ok_or_else(|| DxilError::InvalidIr("AS: invalid numthreads reference".into()))?;
    let dims_raw = md_items(m.md_at(dims_ref)?)?
        .ok_or_else(|| DxilError::InvalidIr("AS: invalid numthreads tuple".into()))?;
    let mut tdims = Vec::new();
    for x in dims_raw {
        tdims.push(parse_int(&x)?);
    }
    while tdims.len() < 3 {
        tdims.push(1);
    }
    let nthreads = tdims[0] * tdims[1] * tdims[2];
    if nthreads <= 0 {
        return Err(DxilError::InvalidIr("AS: invalid numthreads".into()));
    }

    // Rewrite metadata -> cs_6_x
    let sm_name = m
        .named_md("dx.shaderModel")
        .ok_or_else(|| DxilError::InvalidIr("AS: dx.shaderModel metadata not found".into()))?;
    let sm_id = md_ref(&sm_name)
        .ok_or_else(|| DxilError::InvalidIr("AS: invalid dx.shaderModel reference".into()))?;
    m.set_md(
        sm_id,
        &format!("!{{!\"cs\", i32 {}, i32 {}}}", sk.major, sk.minor),
    )?;
    let out_flags = flags | 0x10;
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
    let uav_id = {
        let mut lst = m.list_of(&res[1])?;
        let rid = lst.len() as i64;
        let nid = m.add_md(&format!(
            "!{{i32 {rid}, %struct.RWByteAddressBuffer* undef, !\"\", i32 {EMU_SPACE}, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}}"
        ));
        lst.push(format!("!{nid}"));
        res[1] = format!("!{}", m.add_md(&format!("!{{{}}}", lst.join(", "))));
        rid
    };
    m.set_md(res_ref, &format!("!{{{}}}", res.join(", ")))?;
    ei.eitems[2] = "null".into();
    ei.eitems[3] = format!("!{res_ref}");
    ei.eitems[4] = format!("!{props_id}");
    m.set_md(ei.eid, &format!("!{{{}}}", ei.eitems.join(", ")))?;
    m.lines.retain(|ln| !ln.starts_with("!dx.viewIdState"));

    let nounwind = attr_group(&mut m, "nounwind");
    let readnone = attr_group(&mut m, "nounwind readnone");
    let readonly = attr_group(&mut m, "nounwind readonly");
    let nodup = attr_group(&mut m, "noduplicate nounwind");
    ensure_decl(
        &mut m,
        "dx.op.rawBufferStore.i32",
        &format!(
            "declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32) #{nounwind}"
        ),
    );
    ensure_decl(
        &mut m,
        "dx.op.atomicBinOp.i32",
        &format!(
            "declare i32 @dx.op.atomicBinOp.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32) #{nounwind}"
        ),
    );
    ensure_decl(
        &mut m,
        "dx.op.barrier",
        &format!("declare void @dx.op.barrier(i32, i32) #{nodup}"),
    );
    ensure_decl(
        &mut m,
        "dx.op.flattenedThreadIdInGroup.i32",
        &format!("declare i32 @dx.op.flattenedThreadIdInGroup.i32(i32) #{readnone}"),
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
    m.lines
        .retain(|ln| !(ln.starts_with("declare ") && ln.contains("@dx.op.dispatchMesh.")));

    let fn_name = entry_fn_name(&ei.eitems[0])?;
    let define = format!("define void @{fn_name}()");

    let mut out = Vec::with_capacity(m.lines.len() + 128);
    let mut injected_globals = false;
    let mut in_main = false;
    let mut dm_seq = 0i32;

    for orig_ln in &m.lines {
        if !injected_globals && orig_ln.starts_with("define ") {
            injected_globals = true;
            out.push("@emu.as_pslot = internal addrspace(3) global i32 undef, align 4".into());
            out.push("@emu.as_wbase = internal addrspace(3) global i32 undef, align 4".into());
            out.push("@emu.as_mcount = internal addrspace(3) global i32 undef, align 4".into());
        }
        if orig_ln.starts_with(&define) {
            in_main = true;
            out.push(orig_ln.clone());
            if legacy_handles {
                out.push(format!(
                    "  %emu.uav = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 {uav_id}, i32 0, i1 false)"
                ));
            } else {
                out.push(format!(
                    "  %emu.hu = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 0, i32 0, i32 {EMU_SPACE}, i8 1 }}, i32 0, i1 false)"
                ));
                out.push(
                    "  %emu.uav = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.hu, %dx.types.ResourceProperties { i32 4107, i32 0 })".into(),
                );
            }
            out.push(
                "  %emu.tid = call i32 @dx.op.flattenedThreadIdInGroup.i32(i32 96)".into(),
            );
            continue;
        }
        if in_main && orig_ln.starts_with('}') {
            in_main = false;
            out.push(orig_ln.clone());
            continue;
        }
        if !in_main {
            out.push(orig_ln.clone());
            continue;
        }
        let code = if orig_ln.contains("@dx.op.") {
            orig_ln.split(';').next().unwrap_or(orig_ln).trim_end()
        } else {
            orig_ln.as_str()
        };
        if let Some((mx, my, mz, payload_arg)) = parse_dispatch_mesh(code) {
            let star_pos = payload_arg.find('*').ok_or_else(|| {
                DxilError::InvalidIr(format!("AS: dispatchMesh payload arg invalid: {payload_arg}"))
            })?;
            let ptr_type = payload_arg[..=star_pos].trim();
            let is_gs = ptr_type.contains("addrspace(3)");
            let payload_val = payload_arg
                .rsplit([' ', '\t'])
                .next()
                .unwrap_or(&payload_arg)
                .trim();
            dm_seq += 1;
            let p = format!("emu.dm{dm_seq}");

            out.push("  call void @dx.op.barrier(i32 80, i32 9)".into());
            out.push(format!("  %{p}.xy = mul i32 {mx}, {my}"));
            out.push(format!("  %{p}.tot = mul i32 %{p}.xy, {mz}"));
            out.push(format!("  %{p}.is0 = icmp eq i32 %emu.tid, 0"));
            out.push(format!(
                "  br i1 %{p}.is0, label %{p}.lead, label %{p}.sync"
            ));

            out.push(format!("{p}.lead:"));
            out.push(format!("  %{p}.pos = icmp ugt i32 %{p}.tot, 0"));
            out.push(format!(
                "  br i1 %{p}.pos, label %{p}.alloc, label %{p}.zero"
            ));

            out.push(format!("{p}.zero:"));
            out.push("  store i32 0, i32 addrspace(3)* @emu.as_mcount, align 4".into());
            out.push("  store i32 0, i32 addrspace(3)* @emu.as_pslot, align 4".into());
            out.push("  store i32 0, i32 addrspace(3)* @emu.as_wbase, align 4".into());
            out.push(format!("  br label %{p}.sync"));

            out.push(format!("{p}.alloc:"));
            out.push(format!(
                "  %{p}.ps = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %emu.uav, i32 0, i32 {}, i32 undef, i32 undef, i32 1)",
                AS_HEADER_OFFSET + 4
            ));
            out.push(format!(
                "  %{p}.pok = icmp ult i32 %{p}.ps, {max_payload_slots}"
            ));
            out.push(format!(
                "  %{p}.wb = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %emu.uav, i32 0, i32 {AS_HEADER_OFFSET}, i32 undef, i32 undef, i32 %{p}.tot)"
            ));
            out.push(format!(
                "  %{p}.wfit = icmp ult i32 %{p}.wb, {capped_ms_groups}"
            ));
            out.push(format!("  %{p}.both = and i1 %{p}.pok, %{p}.wfit"));
            out.push(format!("  %{p}.rem = sub i32 {capped_ms_groups}, %{p}.wb"));
            out.push(format!("  %{p}.cl = icmp ult i32 %{p}.tot, %{p}.rem"));
            out.push(format!(
                "  %{p}.mc0 = select i1 %{p}.cl, i32 %{p}.tot, i32 %{p}.rem"
            ));
            out.push(format!("  %{p}.mc = select i1 %{p}.both, i32 %{p}.mc0, i32 0"));
            out.push(format!("  %{p}.ov = icmp ult i32 %{p}.mc, %{p}.tot"));
            out.push(format!(
                "  br i1 %{p}.ov, label %{p}.ovset, label %{p}.ovok"
            ));
            out.push(format!("{p}.ovset:"));
            out.push(format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {}, i32 undef, i32 1, i32 undef, i32 undef, i32 undef, i8 1, i32 4)",
                AS_HEADER_OFFSET + 8
            ));
            out.push(format!("  br label %{p}.ovok"));
            out.push(format!("{p}.ovok:"));
            out.push(format!("  %{p}.endw = add i32 %{p}.wb, %{p}.mc"));
            out.push(format!("  %{p}.hasm = icmp ugt i32 %{p}.mc, 0"));
            out.push(format!(
                "  br i1 %{p}.hasm, label %{p}.dargs, label %{p}.st"
            ));
            out.push(format!("{p}.dargs:"));
            out.push(format!(
                "  %{p}.dummy = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %emu.uav, i32 7, i32 {AS_DISPATCH_ARGS_OFFSET}, i32 undef, i32 undef, i32 %{p}.endw)"
            ));
            out.push(format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 {}, i32 undef, i32 1, i32 1, i32 undef, i32 undef, i8 3, i32 4)",
                AS_DISPATCH_ARGS_OFFSET + 4
            ));
            out.push(format!("  br label %{p}.st"));
            out.push(format!("{p}.st:"));
            out.push(format!(
                "  store i32 %{p}.ps, i32 addrspace(3)* @emu.as_pslot, align 4"
            ));
            out.push(format!(
                "  store i32 %{p}.wb, i32 addrspace(3)* @emu.as_wbase, align 4"
            ));
            out.push(format!(
                "  store i32 %{p}.mc, i32 addrspace(3)* @emu.as_mcount, align 4"
            ));
            out.push(format!("  br label %{p}.sync"));

            out.push(format!("{p}.sync:"));
            out.push("  call void @dx.op.barrier(i32 80, i32 9)".into());
            out.push(format!(
                "  %{p}.mc_t = load i32, i32 addrspace(3)* @emu.as_mcount, align 4"
            ));
            out.push(format!("  %{p}.go = icmp ugt i32 %{p}.mc_t, 0"));
            out.push(format!(
                "  br i1 %{p}.go, label %{p}.work, label %{p}.done"
            ));

            out.push(format!("{p}.work:"));
            out.push(format!(
                "  %{p}.ps_t = load i32, i32 addrspace(3)* @emu.as_pslot, align 4"
            ));
            out.push(format!(
                "  %{p}.wb_t = load i32, i32 addrspace(3)* @emu.as_wbase, align 4"
            ));
            if payload_dwords > 0 {
                let mut elem_ty = ptr_type[..star_pos].trim();
                if let Some(as_pos) = elem_ty.find("addrspace(") {
                    elem_ty = elem_ty[..as_pos].trim();
                }
                let scalar_ptr_suffix = if is_gs { " addrspace(3)*" } else { "*" };
                let mut path = Vec::new();
                let mut cursor = 0i32;
                let mut fields: Vec<PayloadField> = Vec::new();
                collect_payload_fields(&m.lines, elem_ty, &mut path, &mut cursor, &mut fields, 0)?;

                out.push(format!("  %{p}.pb = mul i32 %{p}.ps_t, {payload_stride}"));
                out.push(format!(
                    "  %{p}.po = add i32 %{p}.pb, {AS_PAYLOAD_POOL_OFFSET}"
                ));
                let mut prev_blk = format!("{p}.work");
                for (fi, f) in fields.iter().enumerate() {
                    let fp = format!("{p}.f{fi}");
                    let byte_base = f.dword_offset * 4;
                    if f.array_len <= 0 {
                        out.push(format!("  %{fp}.ok = icmp eq i32 %emu.tid, 0"));
                        out.push(format!(
                            "  br i1 %{fp}.ok, label %{fp}.st, label %{fp}.nx"
                        ));
                        out.push(format!("{fp}.st:"));
                        out.push(format!(
                            "  %{fp}.sp = getelementptr inbounds {elem_ty}, {ptr_type} {payload_val}, {}",
                            format_gep_indices(&f.gep_path, "")
                        ));
                        out.push(format!(
                            "  %{fp}.sv = load {}, {}{scalar_ptr_suffix} %{fp}.sp, align 4",
                            f.scalar_ty, f.scalar_ty
                        ));
                        let vreg = if f.scalar_ty != "i32" {
                            out.push(format!(
                                "  %{fp}.si = bitcast {} %{fp}.sv to i32",
                                f.scalar_ty
                            ));
                            format!("%{fp}.si")
                        } else {
                            format!("%{fp}.sv")
                        };
                        out.push(format!("  %{fp}.da = add i32 %{p}.po, {byte_base}"));
                        out.push(format!(
                            "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 %{fp}.da, i32 undef, i32 {vreg}, i32 undef, i32 undef, i32 undef, i8 1, i32 4)"
                        ));
                        out.push(format!("  br label %{fp}.nx"));
                        out.push(format!("{fp}.nx:"));
                        prev_blk = format!("{fp}.nx");
                    } else {
                        out.push(format!("  br label %{fp}.lp"));
                        out.push(format!("{fp}.lp:"));
                        out.push(format!(
                            "  %{fp}.k = phi i32 [ %emu.tid, %{prev_blk} ], [ %{fp}.kn, %{fp}.bd ]"
                        ));
                        out.push(format!(
                            "  %{fp}.c = icmp ult i32 %{fp}.k, {}",
                            f.array_len
                        ));
                        out.push(format!(
                            "  br i1 %{fp}.c, label %{fp}.bd, label %{fp}.nx"
                        ));
                        out.push(format!("{fp}.bd:"));
                        out.push(format!(
                            "  %{fp}.sp = getelementptr inbounds {elem_ty}, {ptr_type} {payload_val}, {}",
                            format_gep_indices(&f.gep_path, &format!("%{fp}.k"))
                        ));
                        out.push(format!(
                            "  %{fp}.sv = load {}, {}{scalar_ptr_suffix} %{fp}.sp, align 4",
                            f.scalar_ty, f.scalar_ty
                        ));
                        let vreg = if f.scalar_ty != "i32" {
                            out.push(format!(
                                "  %{fp}.si = bitcast {} %{fp}.sv to i32",
                                f.scalar_ty
                            ));
                            format!("%{fp}.si")
                        } else {
                            format!("%{fp}.sv")
                        };
                        out.push(format!("  %{fp}.do = mul i32 %{fp}.k, 4"));
                        out.push(format!("  %{fp}.do2 = add i32 %{fp}.do, {byte_base}"));
                        out.push(format!("  %{fp}.da = add i32 %{p}.po, %{fp}.do2"));
                        out.push(format!(
                            "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 %{fp}.da, i32 undef, i32 {vreg}, i32 undef, i32 undef, i32 undef, i8 1, i32 4)"
                        ));
                        out.push(format!("  %{fp}.kn = add i32 %{fp}.k, {nthreads}"));
                        out.push(format!("  br label %{fp}.lp"));
                        out.push(format!("{fp}.nx:"));
                        prev_blk = format!("{fp}.nx");
                    }
                }
            }
            out.push(format!("  br label %{p}.wstart"));
            out.push(format!("{p}.wstart:"));
            out.push(format!("  br label %{p}.wloop"));
            out.push(format!("{p}.wloop:"));
            out.push(format!(
                "  %{p}.wk = phi i32 [ %emu.tid, %{p}.wstart ], [ %{p}.wkn, %{p}.wbody ]"
            ));
            out.push(format!("  %{p}.wc = icmp ult i32 %{p}.wk, %{p}.mc_t"));
            out.push(format!(
                "  br i1 %{p}.wc, label %{p}.wbody, label %{p}.done"
            ));
            out.push(format!("{p}.wbody:"));
            out.push(format!("  %{p}.lx = urem i32 %{p}.wk, {mx}"));
            out.push(format!("  %{p}.tq = udiv i32 %{p}.wk, {mx}"));
            out.push(format!("  %{p}.ly = urem i32 %{p}.tq, {my}"));
            out.push(format!("  %{p}.lz = udiv i32 %{p}.tq, {my}"));
            out.push(format!("  %{p}.wi = add i32 %{p}.wb_t, %{p}.wk"));
            out.push(format!("  %{p}.wbo = mul i32 %{p}.wi, 16"));
            out.push(format!(
                "  %{p}.wa = add i32 %{p}.wbo, {AS_WORKLIST_OFFSET}"
            ));
            out.push(format!(
                "  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %emu.uav, i32 %{p}.wa, i32 undef, i32 %{p}.ps_t, i32 %{p}.lx, i32 %{p}.ly, i32 %{p}.lz, i8 15, i32 4)"
            ));
            out.push(format!("  %{p}.wkn = add i32 %{p}.wk, {nthreads}"));
            out.push(format!("  br label %{p}.wloop"));
            out.push(format!("{p}.done:"));
            continue;
        }
        if code.contains("@dx.op.dispatchMesh.") {
            return Err(DxilError::Unsupported(format!(
                "AS: unhandled dispatchMesh form: {}",
                code.trim()
            )));
        }
        out.push(orig_ln.clone());
    }

    m.lines = drop_unused_decls(out);
    Ok(AsConvertResult {
        ll: m.to_text(),
        payload_bytes: payload_bytes as u32,
        ntx: tdims[0],
        nty: tdims[1],
        ntz: tdims[2],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AS_FIXTURE: &str = "\
%struct.Payload = type { [32 x i32], float }\n\
@s_Payload = internal addrspace(3) global %struct.Payload undef, align 4\n\
define void @main() {\n\
  call void @dx.op.dispatchMesh.struct.Payload(i32 173, i32 4, i32 1, i32 1, %struct.Payload addrspace(3)* @s_Payload)\n\
  ret void\n\
}\n\
declare void @dx.op.dispatchMesh.struct.Payload(i32, i32, i32, i32, %struct.Payload addrspace(3)*)\n\
!dx.shaderModel = !{!3}\n\
!dx.entryPoints = !{!5}\n\
!3 = !{!\"as\", i32 6, i32 5}\n\
!5 = !{void ()* @main, !\"main\", null, null, !13}\n\
!13 = !{i32 0, i64 0, i32 10, !14}\n\
!14 = !{!15, i32 132}\n\
!15 = !{i32 32, i32 1, i32 1}\n";

    #[test]
    fn converts_as_with_typed_tgsm_payload_copy() {
        let res = convert_as(AS_FIXTURE, AS_MAX_WORKLIST_ENTRIES).unwrap();
        assert_eq!(res.payload_bytes, 132);
        assert_eq!((res.ntx, res.nty, res.ntz), (32, 1, 1));
        assert!(res.ll.contains("!\"cs\", i32 6, i32 5"));
        assert!(res.ll.contains("@emu.as_pslot"));
        assert!(res.ll.contains(&AS_HEADER_OFFSET.to_string()));
        assert!(res.ll.contains(&AS_WORKLIST_OFFSET.to_string()));
        assert!(res.ll.contains(&AS_PAYLOAD_POOL_OFFSET.to_string()));
        assert!(res.ll.contains("getelementptr inbounds %struct.Payload, %struct.Payload addrspace(3)* @s_Payload"));
        assert!(res.ll.contains("bitcast float"));
        assert!(!res.ll.contains("@dx.op.dispatchMesh."));
        assert!(!res.ll.contains("bitcast %struct.Payload"));
    }

    #[test]
    fn rejects_invalid_as_payload_range() {
        let bad = AS_FIXTURE.replace("i32 132", "i32 20000");
        assert!(matches!(
            convert_as(&bad, 1024),
            Err(DxilError::PayloadOutOfRange { .. })
        ));
    }
}

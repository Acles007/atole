//! LLVM 3.7 DXIL bitcode decoder / `.ll` text emitter and structured IR helpers.
//!
//! Combines:
//! - Pure-Rust binary LLVM 3.7 bitcode decoding (`BitcodeModule`) so `mh-dxil`
//!   can read, inspect, and lower DXBC/DXIL containers without `dxcompiler.dll`.
//! - Exact 1:1 Rust port of the text-IR manipulation utilities in
//!   `refs/mesh-hybrid-cpp/src/dxil/llvm_ir.cpp` (`strip_debug_info`,
//!   `lower_native16`, `plan_layout`, `check_linkage`, `collect_payload_fields`,
//!   `add_group_offset`, NaN/Inf sanitization helpers).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use crate::bitcode::{
    decode_char6, Abbrev, AbbrevOp, Bitstream, Block, BlockItem, Record, BLOCKINFO_BLOCK_ID,
    BLOCKINFO_SETBID,
};
use crate::DxilError;

// ---------------------------------------------------------------------------
// Shared ABI 11 / IR constants (mirror llvm_ir.cpp)
// ---------------------------------------------------------------------------

pub const EMU_SPACE: i64 = 999;
pub const SCRATCH_CAP: i64 = 48 << 20;
pub const DRAW_ARGS: i64 = SCRATCH_CAP;
pub const DRAW_ARGS_REGION_BYTES: i64 = 64 * 1024;
pub const INDIRECT_DRAW_ARG_STRIDE: i64 = 20;
pub const INDIRECT_COUNT_RESERVE_BYTES: i64 = 256;
pub const MAX_FAST_GROUPS: i64 =
    (DRAW_ARGS_REGION_BYTES - INDIRECT_COUNT_RESERVE_BYTES) / INDIRECT_DRAW_ARG_STRIDE; // 3264
pub const EMU_VS_PARAMS_OFFSET: i64 =
    DRAW_ARGS + MAX_FAST_GROUPS * INDIRECT_DRAW_ARG_STRIDE;
pub const INDIRECT_COUNT_OFFSET: i64 = DRAW_ARGS + DRAW_ARGS_REGION_BYTES - 16;
pub const TRASH: i64 = SCRATCH_CAP + DRAW_ARGS_REGION_BYTES;
pub const TRASH_REGION_BYTES: i64 = 1 << 20;
pub const AS_HEADER_OFFSET: i64 = TRASH + TRASH_REGION_BYTES; // 0x03110000
pub const AS_HEADER_BYTES: i64 = 256;
pub const AS_DISPATCH_ARGS_OFFSET: i64 = AS_HEADER_OFFSET + 16;
pub const AS_WORKLIST_OFFSET: i64 = AS_HEADER_OFFSET + AS_HEADER_BYTES; // 0x03110100
pub const AS_WORKLIST_ENTRY_BYTES: i64 = 16;
pub const AS_WORKLIST_BYTES: i64 = 4 << 20;
pub const AS_MAX_WORKLIST_ENTRIES: i64 = AS_WORKLIST_BYTES / AS_WORKLIST_ENTRY_BYTES;
pub const AS_PAYLOAD_POOL_OFFSET: i64 = AS_WORKLIST_OFFSET + AS_WORKLIST_BYTES; // 0x03510100
pub const AS_PAYLOAD_POOL_BYTES: i64 = 16 << 20;
pub const AS_MAX_PAYLOAD_BYTES: i64 = 16_384;

const SYSTEM_GENERATED_PS_INPUTS: [&str; 8] = [
    "SV_PrimitiveID",
    "SV_SampleIndex",
    "SV_IsFrontFace",
    "SV_Coverage",
    "SV_InnerCoverage",
    "SV_Barycentrics",
    "SV_ViewID",
    "SV_ShadingRate",
];

pub const LOWER16_LOADS: [&str; 10] = [
    "bufferLoad",
    "textureLoad",
    "sample",
    "sampleLevel",
    "sampleGrad",
    "sampleBias",
    "sampleCmp",
    "sampleCmpLevelZero",
    "textureGather",
    "textureGatherCmp",
];

#[inline]
pub fn is_system_generated_ps_input(name: &str) -> bool {
    SYSTEM_GENERATED_PS_INPUTS.contains(&name)
}

#[inline]
pub fn is_lower16_load(op: &str) -> bool {
    LOWER16_LOADS.contains(&op)
}

// ===========================================================================
// PART A — Pure-Rust LLVM 3.7 binary bitcode decoder & `.ll` emitter
// ===========================================================================

const BLOCK_MODULE: u32 = 8;
const BLOCK_PARAMATTR: u32 = 9;
const BLOCK_PARAMATTR_GROUP: u32 = 10;
const BLOCK_CONSTANTS: u32 = 11;
const BLOCK_FUNCTION: u32 = 12;
const BLOCK_VALUE_SYMTAB: u32 = 14;
const BLOCK_METADATA: u32 = 15;
const BLOCK_METADATA_ATTACHMENT: u32 = 16;
const BLOCK_TYPE_NEW: u32 = 17;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlvmType {
    Void,
    Half,
    Float,
    Double,
    X86Fp80,
    Fp128,
    PpcFp128,
    Label,
    Metadata,
    Integer(u32),
    Pointer(usize, u32), // (pointee_ty_id, addrspace)
    Array(u64, usize),
    Vector(u64, usize),
    StructAnon {
        packed: bool,
        fields: Vec<usize>,
    },
    StructNamed {
        name: String,
        packed: bool,
        opaque: bool,
        fields: Vec<usize>,
    },
    Function {
        is_vararg: bool,
        ret: usize,
        params: Vec<usize>,
    },
    Opaque,
}

#[derive(Clone, Debug)]
struct ParamAttrGroup {
    slot_index: u64,
    text: String,
}

#[derive(Clone, Debug)]
enum GlobalValKind {
    GlobalVar {
        elem_ty_id: usize,
        is_const: bool,
        addr_space: u32,
        init_id: Option<usize>,
        linkage: u64,
        align: u32,
    },
    Function {
        fn_ty_id: usize,
        is_proto: bool,
        attr_list_id: usize, // 0 = none, 1-based into attr_lists
    },
    Constant(ConstantExpr),
    Param,
    Inst,
}

#[derive(Clone, Debug)]
enum ConstantExpr {
    Null,
    Undef,
    Int(Vec<u8>), // LE magnitude/two's-comp bytes or i64 via helper
    Int64(i64),
    FloatBits(u64), // raw bits: f16 in low 16, f32 in low 32, f64 in all 64
    Aggregate(Vec<usize>),
    Bytes(Vec<u8>),
    BinOp {
        opcode: u64,
        lhs: usize,
        rhs: usize,
    },
    Cast {
        opcode: u64,
        val: usize,
        dest_ty: usize,
    },
    Gep {
        inbounds: bool,
        elem_ty: Option<usize>,
        ops: Vec<usize>,
    },
    Select {
        cond: usize,
        t: usize,
        f: usize,
    },
    ExtractElt {
        vec: usize,
        idx: usize,
    },
    InsertElt {
        vec: usize,
        elt: usize,
        idx: usize,
    },
    ShuffleVec {
        v1: usize,
        v2: usize,
        mask: usize,
    },
    Cmp {
        pred: u64,
        lhs: usize,
        rhs: usize,
    },
}

#[derive(Clone, Debug)]
struct ValueEntry {
    ty_id: usize,
    name: Option<String>,
    kind: GlobalValKind,
}

#[derive(Clone, Debug)]
enum MdNodeKind {
    String(String),
    Value { ty_id: usize, val_id: usize },
    Tuple { distinct: bool, ops: Vec<Option<usize>> },
    Unsupported,
}

#[derive(Clone, Debug)]
struct NamedMd {
    name: String,
    nodes: Vec<usize>,
}

#[derive(Clone, Debug)]
enum InstKind {
    BinOp {
        opcode: u64,
        flags: u64,
        lhs: usize,
        rhs: usize,
    },
    Cast {
        opcode: u64,
        val: usize,
        dest_ty: usize,
    },
    Gep {
        inbounds: bool,
        explicit_elem_ty: Option<usize>,
        ptr: usize,
        indices: Vec<usize>,
    },
    Select {
        cond: usize,
        t: usize,
        f: usize,
    },
    ExtractElt {
        vec: usize,
        idx: usize,
    },
    InsertElt {
        vec: usize,
        elt: usize,
        idx: usize,
    },
    ShuffleVec {
        v1: usize,
        v2: usize,
        mask: usize,
    },
    Cmp {
        pred: u64,
        fmf: u64,
        lhs: usize,
        rhs: usize,
    },
    Ret(Option<usize>),
    BrUncond(usize),
    BrCond {
        cond: usize,
        t: usize,
        f: usize,
    },
    Switch {
        cond: usize,
        default_bb: usize,
        cases: Vec<(usize, usize)>,
    },
    Unreachable,
    Phi {
        ty_id: usize,
        incoming: Vec<(usize, usize)>, // (val_id, bb_idx)
    },
    Alloca {
        elem_ty: usize,
        size_val: usize,
        align: u32,
        inalloca: bool,
    },
    Load {
        ptr: usize,
        elem_ty: Option<usize>,
        align: u32,
        is_volatile: bool,
    },
    Store {
        ptr: usize,
        val: usize,
        align: u32,
        is_volatile: bool,
    },
    ExtractVal {
        agg: usize,
        indices: Vec<u64>,
    },
    InsertVal {
        agg: usize,
        val: usize,
        indices: Vec<u64>,
    },
    Call {
        tail: bool,
        must_tail: bool,
        callee: usize,
        args: Vec<(CallArg, usize)>, // (arg, param_ty_id)
    },
    Fence {
        ordering: u64,
        synch_scope: u64,
    },
    AtomicRmw {
        ptr: usize,
        val: usize,
        op: u64,
        is_volatile: bool,
        ordering: u64,
        synch_scope: u64,
    },
    CmpXchg {
        ptr: usize,
        cmp: usize,
        new_val: usize,
        is_volatile: bool,
        succ_ord: u64,
        fail_ord: u64,
        synch_scope: u64,
        is_weak: bool,
    },
    Opaque(u32),
}

#[derive(Clone, Debug)]
enum CallArg {
    Value(usize),
    Metadata(Option<usize>),
}

#[derive(Clone, Debug)]
struct Inst {
    ty_id: usize, // void if non-value
    bb_idx: usize,
    val_id: Option<usize>, // Some(id) if produces a value
    kind: InstKind,
}

#[derive(Clone, Debug)]
struct FunctionDef {
    fn_val_id: usize,
    num_blocks: usize,
    bb_names: HashMap<usize, String>,
    insts: Vec<Inst>,
    local_values: Vec<ValueEntry>,
}

/// Decoded LLVM 3.7 module from DXIL bitcode.
#[derive(Clone, Debug)]
pub struct BitcodeModule {
    pub version: u64,
    pub triple: String,
    pub datalayout: String,
    pub types: Vec<LlvmType>,
    attr_groups: BTreeMap<u64, ParamAttrGroup>,
    attr_lists: Vec<Vec<u64>>,
    values: Vec<ValueEntry>,
    metadata: Vec<MdNodeKind>,
    named_md: Vec<NamedMd>,
    functions: Vec<FunctionDef>,
}

fn decode_signed_vbr(v: u64) -> i64 {
    let low = (v >> 1) as i64;
    if (v & 1) != 0 {
        -low
    } else {
        low
    }
}

fn decode_signed_vbr_exact(v: u64) -> i64 {
    // LLVM 3.7 `BitcodeReader::DecodeSignRotatedValue`:
    // 0->0, 1->i64::MIN, 2->1, 3->-1, 4->2, 5->-2, ...
    // (Note: PHI uses sign-magnitude: if v & 1 != 0 then -(v >> 1) else (v >> 1)!)
    if v == 1 {
        return i64::MIN;
    }
    if (v & 1) != 0 {
        ((v >> 1) as i64).wrapping_neg()
    } else {
        (v >> 1) as i64
    }
}

fn decode_align(raw: u64) -> u32 {
    let exp = raw & 0x1F;
    if exp == 0 {
        0
    } else {
        1u32.checked_shl((exp - 1) as u32).unwrap_or(0)
    }
}

fn decode_llvm37_enum_attr(code: u64) -> Option<&'static str> {
    Some(match code {
        1 => "align",
        2 => "alwaysinline",
        3 => "byval",
        4 => "inlinehint",
        5 => "inreg",
        6 => "minsize",
        7 => "naked",
        8 => "nest",
        9 => "noalias",
        10 => "nobuiltin",
        11 => "nocapture",
        12 => "noduplicate",
        13 => "noimplicitfloat",
        14 => "noinline",
        15 => "nonlazybind",
        16 => "noredzone",
        17 => "noreturn",
        18 => "nounwind",
        19 => "optsize",
        20 => "readnone",
        21 => "readonly",
        22 => "returned",
        23 => "returns_twice",
        24 => "signext",
        25 => "alignstack",
        26 => "ssp",
        27 => "sspreq",
        28 => "sspstrong",
        29 => "sret",
        30 => "sanitize_address",
        31 => "sanitize_thread",
        32 => "sanitize_memory",
        33 => "uwtable",
        34 => "zeroext",
        35 => "builtin",
        36 => "cold",
        37 => "optnone",
        38 => "inalloca",
        39 => "nonnull",
        40 => "jumptable",
        41 => "dereferenceable",
        42 => "dereferenceable_or_null",
        43 => "convergent",
        44 => "safestack",
        45 => "argmemonly",
        _ => return None,
    })
}

fn is_op_char6(ab: &Abbrev, full_idx: usize) -> bool {
    let mut pos = 0usize;
    for op in &ab.ops {
        match op {
            AbbrevOp::Array(elt) => {
                return matches!(elt.as_ref(), AbbrevOp::Char6);
            }
            AbbrevOp::Blob => return false,
            other => {
                if pos == full_idx {
                    return matches!(other, AbbrevOp::Char6);
                }
                pos += 1;
            }
        }
    }
    false
}

fn rec_string_with_abbrevs(rec: &Record, abbrevs: &[Abbrev], start_op: usize) -> String {
    if let Some(blob) = &rec.blob {
        return String::from_utf8_lossy(blob).into_owned();
    }
    let ab = rec
        .abbrev_id
        .and_then(|aid| aid.checked_sub(4))
        .and_then(|idx| abbrevs.get(idx as usize));
    let mut bytes = Vec::with_capacity(rec.ops.len().saturating_sub(start_op));
    for (rel, &v) in rec.ops.iter().enumerate().skip(start_op) {
        let b = if ab.map(|a| is_op_char6(a, rel + 1)).unwrap_or(false) {
            decode_char6(v).unwrap_or((v & 0xFF) as u8)
        } else {
            (v & 0xFF) as u8
        };
        bytes.push(b);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn block_abbrev_table(
    blk: &Block,
    blockinfo: &HashMap<u32, Vec<Abbrev>>,
) -> Vec<Abbrev> {
    let mut abbrevs = blockinfo.get(&blk.id).cloned().unwrap_or_default();
    for item in &blk.items {
        if let BlockItem::DefineAbbrev(ab) = item {
            abbrevs.push(ab.clone());
        }
    }
    abbrevs
}

fn collect_blockinfo_from_items(items: &[BlockItem], map: &mut HashMap<u32, Vec<Abbrev>>) {
    for item in items {
        if let BlockItem::SubBlock(blk) = item {
            if blk.id == BLOCKINFO_BLOCK_ID {
                let mut cur_bid = None;
                for sub in &blk.items {
                    match sub {
                        BlockItem::Record(r) if r.code == BLOCKINFO_SETBID => {
                            cur_bid = r.ops.first().map(|&v| v as u32);
                        }
                        BlockItem::DefineAbbrev(ab) => {
                            if let Some(bid) = cur_bid {
                                map.entry(bid).or_default().push(ab.clone());
                            }
                        }
                        _ => {}
                    }
                }
            } else {
                collect_blockinfo_from_items(&blk.items, map);
            }
        }
    }
}

fn collect_blockinfo_abbrevs(bs: &Bitstream) -> HashMap<u32, Vec<Abbrev>> {
    let mut map: HashMap<u32, Vec<Abbrev>> = HashMap::new();
    collect_blockinfo_from_items(&bs.items, &mut map);
    map
}

fn rec_string_with_ops(ops: &[u64]) -> String {
    let bytes: Vec<u8> = ops.iter().map(|&v| (v & 0xFF) as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn decode_type_block(
    blk: &Block,
    blockinfo: &HashMap<u32, Vec<Abbrev>>,
) -> Result<Vec<LlvmType>, DxilError> {
    let mut types = Vec::new();
    let mut pending_struct_name: Option<String> = None;
    let mut abbrevs = blockinfo.get(&blk.id).cloned().unwrap_or_default();

    for item in &blk.items {
        match item {
            BlockItem::DefineAbbrev(ab) => abbrevs.push(ab.clone()),
            BlockItem::Record(rec) => match rec.code {
            1 => {
                // NUMENTRY
                if let Some(&n) = rec.ops.first() {
                    if n <= 1 << 20 {
                        types.reserve(n as usize);
                    }
                }
            }
            2 => types.push(LlvmType::Void),
            3 => types.push(LlvmType::Float),
            4 => types.push(LlvmType::Double),
            5 => types.push(LlvmType::Label),
            6 => types.push(LlvmType::Opaque),
            7 => {
                let w = *rec
                    .ops
                    .first()
                    .ok_or_else(|| DxilError::InvalidBitcode("TYPE INTEGER missing width".into()))?;
                types.push(LlvmType::Integer(w as u32));
            }
            8 => {
                if rec.ops.len() < 2 {
                    return Err(DxilError::InvalidBitcode("TYPE POINTER truncated".into()));
                }
                types.push(LlvmType::Pointer(rec.ops[0] as usize, rec.ops[1] as u32));
            }
            9 => {
                // FUNCTION_OLD: [vararg, attrid, retty, paramty...]
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("TYPE FUNCTION_OLD truncated".into()));
                }
                types.push(LlvmType::Function {
                    is_vararg: rec.ops[0] != 0,
                    ret: rec.ops[2] as usize,
                    params: rec.ops[3..].iter().map(|&x| x as usize).collect(),
                });
            }
            10 => types.push(LlvmType::Half),
            11 => {
                if rec.ops.len() < 2 {
                    return Err(DxilError::InvalidBitcode("TYPE ARRAY truncated".into()));
                }
                types.push(LlvmType::Array(rec.ops[0], rec.ops[1] as usize));
            }
            12 => {
                if rec.ops.len() < 2 {
                    return Err(DxilError::InvalidBitcode("TYPE VECTOR truncated".into()));
                }
                types.push(LlvmType::Vector(rec.ops[0], rec.ops[1] as usize));
            }
            13 => types.push(LlvmType::X86Fp80),
            14 => types.push(LlvmType::Fp128),
            15 => types.push(LlvmType::PpcFp128),
            16 => types.push(LlvmType::Metadata),
            18 => {
                if rec.ops.is_empty() {
                    return Err(DxilError::InvalidBitcode("TYPE STRUCT_ANON empty".into()));
                }
                types.push(LlvmType::StructAnon {
                    packed: rec.ops[0] != 0,
                    fields: rec.ops[1..].iter().map(|&x| x as usize).collect(),
                });
            }
            19 => {
                pending_struct_name = Some(rec_string_with_abbrevs(rec, &abbrevs, 0));
            }
            20 => {
                if rec.ops.is_empty() {
                    return Err(DxilError::InvalidBitcode("TYPE STRUCT_NAMED empty".into()));
                }
                let name = pending_struct_name.take().unwrap_or_default();
                types.push(LlvmType::StructNamed {
                    name,
                    packed: rec.ops[0] != 0,
                    opaque: false,
                    fields: rec.ops[1..].iter().map(|&x| x as usize).collect(),
                });
            }
            21 => {
                // FUNCTION: [vararg, retty, paramty...]
                if rec.ops.len() < 2 {
                    return Err(DxilError::InvalidBitcode("TYPE FUNCTION truncated".into()));
                }
                types.push(LlvmType::Function {
                    is_vararg: rec.ops[0] != 0,
                    ret: rec.ops[1] as usize,
                    params: rec.ops[2..].iter().map(|&x| x as usize).collect(),
                });
            }
            22 => {
                let name = pending_struct_name.take().unwrap_or_default();
                types.push(LlvmType::StructNamed {
                    name,
                    packed: false,
                    opaque: true,
                    fields: Vec::new(),
                });
            }
            _ => {}
            }
            BlockItem::SubBlock(_) => {}
        }
    }
    Ok(types)
}

fn decode_paramattr_group_block(blk: &Block) -> BTreeMap<u64, ParamAttrGroup> {
    let mut out = BTreeMap::new();
    for rec in blk.records() {
        if rec.code != 3 || rec.ops.len() < 2 {
            continue;
        }
        let group_id = rec.ops[0];
        let slot_index = rec.ops[1];
        let mut parts = Vec::new();
        let mut i = 2usize;
        while i < rec.ops.len() {
            let kind = rec.ops[i];
            i += 1;
            match kind {
                0 => {
                    if let Some(&attr_code) = rec.ops.get(i) {
                        i += 1;
                        if let Some(name) = decode_llvm37_enum_attr(attr_code) {
                            parts.push(name.to_string());
                        }
                    }
                }
                1 => {
                    if i + 1 < rec.ops.len() {
                        let attr_code = rec.ops[i];
                        let val = rec.ops[i + 1];
                        i += 2;
                        if let Some(name) = decode_llvm37_enum_attr(attr_code) {
                            if name == "align" || name == "alignstack" {
                                parts.push(format!("{name} {val}"));
                            } else {
                                parts.push(format!("{name}({val})"));
                            }
                        }
                    } else {
                        break;
                    }
                }
                3 => {
                    let start = i;
                    while i < rec.ops.len() && rec.ops[i] != 0 {
                        i += 1;
                    }
                    let key = rec_string_with_ops(&rec.ops[start..i]);
                    if i < rec.ops.len() {
                        i += 1;
                    }
                    parts.push(format!("\"{}\"", escape_llvm_str(&key)));
                }
                4 => {
                    let ks = i;
                    while i < rec.ops.len() && rec.ops[i] != 0 {
                        i += 1;
                    }
                    let key = rec_string_with_ops(&rec.ops[ks..i]);
                    if i < rec.ops.len() {
                        i += 1;
                    }
                    let vs = i;
                    while i < rec.ops.len() && rec.ops[i] != 0 {
                        i += 1;
                    }
                    let val = rec_string_with_ops(&rec.ops[vs..i]);
                    if i < rec.ops.len() {
                        i += 1;
                    }
                    parts.push(format!(
                        "\"{}\"=\"{}\"",
                        escape_llvm_str(&key),
                        escape_llvm_str(&val)
                    ));
                }
                _ => break,
            }
        }
        out.insert(
            group_id,
            ParamAttrGroup {
                slot_index,
                text: parts.join(" "),
            },
        );
    }
    out
}

fn decode_paramattr_block(blk: &Block) -> Vec<Vec<u64>> {
    let mut out = Vec::new();
    for rec in blk.records() {
        if rec.code == 2 {
            out.push(rec.ops.clone());
        }
    }
    out
}

fn decode_constants_block(
    blk: &Block,
    types: &[LlvmType],
    values: &mut Vec<ValueEntry>,
) -> Result<(), DxilError> {
    let mut cur_ty = 0usize;
    for rec in blk.records() {
        match rec.code {
            1 => {
                // SETTYPE
                cur_ty = *rec
                    .ops
                    .first()
                    .ok_or_else(|| DxilError::InvalidBitcode("CONST SETTYPE empty".into()))?
                    as usize;
            }
            2 => values.push(ValueEntry {
                ty_id: cur_ty,
                name: None,
                kind: GlobalValKind::Constant(ConstantExpr::Null),
            }),
            3 => values.push(ValueEntry {
                ty_id: cur_ty,
                name: None,
                kind: GlobalValKind::Constant(ConstantExpr::Undef),
            }),
            4 => {
                let raw = rec.ops.first().copied().unwrap_or(0);
                let signed = decode_signed_vbr_exact(raw);
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Int64(signed)),
                });
            }
            5 => {
                // WIDE_INTEGER
                let mut bytes = Vec::with_capacity(rec.ops.len() * 8);
                for &w in &rec.ops {
                    let s = decode_signed_vbr_exact(w) as u64;
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Int(bytes)),
                });
            }
            6 => {
                let bits = rec.ops.first().copied().unwrap_or(0);
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::FloatBits(bits)),
                });
            }
            7 => {
                let elts = rec.ops.iter().map(|&x| x as usize).collect();
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Aggregate(elts)),
                });
            }
            8 | 9 => {
                let mut bytes: Vec<u8> = rec.ops.iter().map(|&x| (x & 0xFF) as u8).collect();
                if rec.code == 9 {
                    bytes.push(0);
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Bytes(bytes)),
                });
            }
            10 => {
                // CE_BINOP: [op, lhs, rhs]
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("CE_BINOP truncated".into()));
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::BinOp {
                        opcode: rec.ops[0],
                        lhs: rec.ops[1] as usize,
                        rhs: rec.ops[2] as usize,
                    }),
                });
            }
            11 => {
                // CE_CAST: [op, val_ty, val]
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("CE_CAST truncated".into()));
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Cast {
                        opcode: rec.ops[0],
                        val: rec.ops[2] as usize,
                        dest_ty: cur_ty,
                    }),
                });
            }
            12 | 20 => {
                // CE_GEP / CE_INBOUNDS_GEP
                let inbounds = rec.code == 20;
                let mut idx = 0usize;
                let mut elem_ty = None;
                // In LLVM 3.7: if ops.len() is odd, ops[0] may be explicit elem_ty.
                if let Some(&first) = rec.ops.first() {
                    let is_explicit = if inbounds {
                        // In DXIL LLVM 3.7, CE_INBOUNDS_GEP starts with [elem_ty, ptr_ty, ptr, idx_ty, idx...]
                        // Detect by checking whether first < types.len() and ops.len() >= 5 and ops.len() % 2 == 1.
                        rec.ops.len() >= 5 && rec.ops.len() % 2 == 1 && (first as usize) < types.len()
                    } else {
                        rec.ops.len() >= 5 && rec.ops.len() % 2 == 1 && (first as usize) < types.len()
                    };
                    if is_explicit {
                        elem_ty = Some(first as usize);
                        idx = 1;
                    }
                }
                let mut ops = Vec::new();
                while idx + 1 < rec.ops.len() {
                    ops.push(rec.ops[idx + 1] as usize);
                    idx += 2;
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Gep {
                        inbounds,
                        elem_ty,
                        ops,
                    }),
                });
            }
            13 => {
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("CE_SELECT truncated".into()));
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Select {
                        cond: rec.ops[0] as usize,
                        t: rec.ops[1] as usize,
                        f: rec.ops[2] as usize,
                    }),
                });
            }
            14 => {
                if rec.ops.len() >= 3 {
                    values.push(ValueEntry {
                        ty_id: cur_ty,
                        name: None,
                        kind: GlobalValKind::Constant(ConstantExpr::ExtractElt {
                            vec: rec.ops[1] as usize,
                            idx: rec.ops[2] as usize,
                        }),
                    });
                }
            }
            15 => {
                if rec.ops.len() >= 4 {
                    values.push(ValueEntry {
                        ty_id: cur_ty,
                        name: None,
                        kind: GlobalValKind::Constant(ConstantExpr::InsertElt {
                            vec: rec.ops[1] as usize,
                            elt: rec.ops[2] as usize,
                            idx: rec.ops[3] as usize,
                        }),
                    });
                }
            }
            16 => {
                if rec.ops.len() >= 4 {
                    values.push(ValueEntry {
                        ty_id: cur_ty,
                        name: None,
                        kind: GlobalValKind::Constant(ConstantExpr::ShuffleVec {
                            v1: rec.ops[1] as usize,
                            v2: rec.ops[2] as usize,
                            mask: rec.ops[3] as usize,
                        }),
                    });
                }
            }
            17 => {
                if rec.ops.len() >= 4 {
                    values.push(ValueEntry {
                        ty_id: cur_ty,
                        name: None,
                        kind: GlobalValKind::Constant(ConstantExpr::Cmp {
                            pred: rec.ops[3],
                            lhs: rec.ops[2] as usize,
                            rhs: rec.ops[3] as usize,
                        }),
                    });
                }
            }
            22 => {
                // DATA (LLVM 3.7 dense array/vector constant)
                let elem_bytes = match types.get(cur_ty) {
                    Some(LlvmType::Array(_, et)) | Some(LlvmType::Vector(_, et)) => {
                        match types.get(*et) {
                            Some(LlvmType::Integer(w)) => (*w as usize).max(8).div_ceil(8),
                            Some(LlvmType::Half) => 2,
                            Some(LlvmType::Float) => 4,
                            Some(LlvmType::Double) => 8,
                            _ => 4,
                        }
                    }
                    _ => 4,
                };
                let mut raw = Vec::with_capacity(rec.ops.len() * elem_bytes);
                for &v in &rec.ops {
                    let le = v.to_le_bytes();
                    raw.extend_from_slice(&le[..elem_bytes.min(8)]);
                }
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Bytes(raw)),
                });
            }
            _ => {
                values.push(ValueEntry {
                    ty_id: cur_ty,
                    name: None,
                    kind: GlobalValKind::Constant(ConstantExpr::Undef),
                });
            }
        }
    }
    Ok(())
}

fn decode_metadata_block(
    blk: &Block,
    blockinfo: &HashMap<u32, Vec<Abbrev>>,
    md_out: &mut Vec<MdNodeKind>,
    named_out: &mut Vec<NamedMd>,
) {
    let mut pending_name: Option<String> = None;
    let mut abbrevs = blockinfo.get(&blk.id).cloned().unwrap_or_default();
    for item in &blk.items {
        match item {
            BlockItem::DefineAbbrev(ab) => abbrevs.push(ab.clone()),
            BlockItem::Record(rec) => match rec.code {
            1 => {
                // METADATA_STRING
                let s = rec_string_with_abbrevs(rec, &abbrevs, 0);
                md_out.push(MdNodeKind::String(s));
            }
            2 => {
                // METADATA_VALUE: [ty_id, val_id]
                if rec.ops.len() >= 2 {
                    md_out.push(MdNodeKind::Value {
                        ty_id: rec.ops[0] as usize,
                        val_id: rec.ops[1] as usize,
                    });
                } else {
                    md_out.push(MdNodeKind::Unsupported);
                }
            }
            3 | 5 => {
                // METADATA_NODE / METADATA_DISTINCT_NODE
                let ops = rec
                    .ops
                    .iter()
                    .map(|&v| if v == 0 { None } else { Some((v - 1) as usize) })
                    .collect();
                md_out.push(MdNodeKind::Tuple {
                    distinct: rec.code == 5,
                    ops,
                });
            }
            4 => {
                // METADATA_NAME
                pending_name = Some(rec_string_with_abbrevs(rec, &abbrevs, 0));
            }
            10 => {
                // METADATA_NAMED_NODE
                let name = pending_name.take().unwrap_or_default();
                let nodes = rec.ops.iter().map(|&v| v as usize).collect();
                named_out.push(NamedMd { name, nodes });
            }
            6 | 7 | 11 => {
                // KIND / ATTACHMENT / STRINGS — no node ID consumed
            }
            other => {
                // Debug metadata nodes (12..=34) still consume a metadata slot ID.
                if (12..=34).contains(&other) || other == 8 || other == 9 {
                    md_out.push(MdNodeKind::Unsupported);
                }
            }
            }
            BlockItem::SubBlock(_) => {}
        }
    }
}

type SymtabEntries = (Vec<(usize, String)>, Vec<(usize, String)>);

fn decode_value_symtab(
    blk: &Block,
    blockinfo: &HashMap<u32, Vec<Abbrev>>,
) -> SymtabEntries {
    let mut vals = Vec::new();
    let mut bbs = Vec::new();
    let mut abbrevs = blockinfo.get(&blk.id).cloned().unwrap_or_default();
    for item in &blk.items {
        match item {
            BlockItem::DefineAbbrev(ab) => abbrevs.push(ab.clone()),
            BlockItem::Record(rec) => match rec.code {
            1 => {
                // VST_CODE_ENTRY
                if rec.ops.len() >= 2 {
                    let id = rec.ops[0] as usize;
                    let name = rec_string_with_abbrevs(rec, &abbrevs, 1);
                    vals.push((id, name));
                }
            }
            2 => {
                // VST_CODE_BBENTRY
                if rec.ops.len() >= 2 {
                    let id = rec.ops[0] as usize;
                    let name = rec_string_with_abbrevs(rec, &abbrevs, 1);
                    bbs.push((id, name));
                }
            }
            _ => {}
            }
            BlockItem::SubBlock(_) => {}
        }
    }
    (vals, bbs)
}

fn get_val_ty(
    val_id: usize,
    mod_values: &[ValueEntry],
    local_values: &[ValueEntry],
) -> Option<usize> {
    if val_id < mod_values.len() {
        Some(mod_values[val_id].ty_id)
    } else {
        local_values
            .get(val_id - mod_values.len())
            .map(|e| e.ty_id)
    }
}

fn resolve_rel_val(
    raw: u64,
    cur_val_id: usize,
    relative: bool,
) -> usize {
    if relative {
        // LLVM bitcode relative IDs are 32-bit unsigned wraparound deltas.
        (cur_val_id as u32).wrapping_sub(raw as u32) as usize
    } else {
        raw as usize
    }
}

fn decode_function_block(
    blk: &Block,
    fn_val_id: usize,
    types: &[LlvmType],
    mod_values: &[ValueEntry],
    blockinfo: &HashMap<u32, Vec<Abbrev>>,
    relative: bool,
) -> Result<FunctionDef, DxilError> {
    let fn_ty_id = match mod_values.get(fn_val_id) {
        Some(ValueEntry {
            kind: GlobalValKind::Function { fn_ty_id, .. },
            ..
        }) => *fn_ty_id,
        _ => {
            return Err(DxilError::InvalidBitcode(
                "FUNCTION_BLOCK has no matching function declaration".into(),
            ))
        }
    };
    let param_tys = match types.get(fn_ty_id) {
        Some(LlvmType::Function { params, .. }) => params.clone(),
        _ => Vec::new(),
    };

    let mut local_values = Vec::new();
    for &pty in &param_tys {
        local_values.push(ValueEntry {
            ty_id: pty,
            name: None,
            kind: GlobalValKind::Param,
        });
    }

    // First decode nested CONSTANTS_BLOCK(s) before instructions because
    // LLVM 3.7 emits function-local constants right after DECLAREBLOCKS.
    let mut local_md = Vec::new();
    let mut dummy_named = Vec::new();
    let mut val_names = Vec::new();
    let mut bb_names = HashMap::new();
    let mut inst_dbg: HashMap<usize, usize> = HashMap::new();
    let mut num_blocks = 0usize;

    for item in &blk.items {
        if let BlockItem::SubBlock(sub) = item {
            match sub.id {
                BLOCK_CONSTANTS => decode_constants_block(sub, types, &mut local_values)?,
                BLOCK_METADATA => {
                    decode_metadata_block(sub, blockinfo, &mut local_md, &mut dummy_named)
                }
                BLOCK_VALUE_SYMTAB => {
                    let (vs, bbs) = decode_value_symtab(sub, blockinfo);
                    val_names = vs;
                    for (bb, nm) in bbs {
                        bb_names.insert(bb, nm);
                    }
                }
                BLOCK_METADATA_ATTACHMENT => {
                    for rec in sub.records() {
                        if rec.code == 11 {
                            // METADATA_ATTACHMENT: [inst_idx, kind, md_id, ...]
                            // Wait: in function blocks record 11 is pairs [kind, md_id] after optional inst_idx.
                            if rec.ops.len() >= 3 && rec.ops.len() % 2 == 1 {
                                let inst_idx = rec.ops[0] as usize;
                                let mut i = 1;
                                while i + 1 < rec.ops.len() {
                                    if rec.ops[i] == 0 {
                                        inst_dbg.insert(inst_idx, rec.ops[i + 1] as usize);
                                    }
                                    i += 2;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut insts = Vec::new();
    let mut cur_bb = 0usize;
    let mod_len = mod_values.len();

    let read_val_and_ty = |ops: &[u64],
                           pos: &mut usize,
                           cur_id: usize,
                           local_vals: &[ValueEntry]|
     -> Result<(usize, usize), DxilError> {
        let raw = *ops
            .get(*pos)
            .ok_or_else(|| DxilError::InvalidBitcode("instruction operand missing".into()))?;
        *pos += 1;
        let vid = resolve_rel_val(raw, cur_id, relative);
        if let Some(ty) = get_val_ty(vid, mod_values, local_vals) {
            Ok((vid, ty))
        } else {
            // Forward reference: explicit type ID follows.
            let ty = *ops
                .get(*pos)
                .ok_or_else(|| DxilError::InvalidBitcode("forward ref missing type".into()))?
                as usize;
            *pos += 1;
            Ok((vid, ty))
        }
    };

    for rec in blk.records() {
        let cur_id = mod_len + local_values.len();
        let _next_inst_idx = insts.len();
        match rec.code {
            1 => {
                // DECLAREBLOCKS
                num_blocks = rec.ops.first().copied().unwrap_or(0) as usize;
            }
            2 => {
                // BINOP
                let mut pos = 0;
                let (lhs, ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let rhs_raw = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("BINOP missing rhs".into()))?;
                pos += 1;
                let rhs = resolve_rel_val(rhs_raw, cur_id, relative);
                let opcode = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("BINOP missing opcode".into()))?;
                pos += 1;
                let flags = rec.ops.get(pos).copied().unwrap_or(0);
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::BinOp {
                        opcode,
                        flags,
                        lhs,
                        rhs,
                    },
                });
            }
            3 => {
                // CAST: [val, (opt ty), dest_ty, opcode]
                let mut pos = 0;
                let (val, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let dest_ty = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("CAST missing dest_ty".into()))?
                    as usize;
                pos += 1;
                let opcode = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("CAST missing opcode".into()))?;
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: dest_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: dest_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Cast {
                        opcode,
                        val,
                        dest_ty,
                    },
                });
            }
            4 | 43 => {
                // GEP_OLD (4) / GEP (43)
                let (inbounds, explicit_elem_ty, mut pos) = if rec.code == 43 {
                    if rec.ops.len() < 3 {
                        return Err(DxilError::InvalidBitcode("GEP truncated".into()));
                    }
                    (rec.ops[0] != 0, Some(rec.ops[1] as usize), 2usize)
                } else {
                    (false, None, 0usize)
                };
                let (ptr, ptr_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let mut indices = Vec::new();
                while pos < rec.ops.len() {
                    let (idx_v, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                    indices.push(idx_v);
                }
                let result_ty = compute_gep_result_ty(
                    types,
                    ptr_ty,
                    explicit_elem_ty,
                    &indices,
                    mod_values,
                    &local_values,
                );
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: result_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: result_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Gep {
                        inbounds,
                        explicit_elem_ty,
                        ptr,
                        indices,
                    },
                });
            }
            5 | 29 => {
                // SELECT / VSELECT
                let mut pos = 0;
                let (t, ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let f_raw = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("SELECT missing false val".into()))?;
                pos += 1;
                let f = resolve_rel_val(f_raw, cur_id, relative);
                let cond = if rec.code == 29 {
                    let (c, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                    c
                } else {
                    let c_raw = *rec
                        .ops
                        .get(pos)
                        .ok_or_else(|| DxilError::InvalidBitcode("SELECT missing cond".into()))?;
                    resolve_rel_val(c_raw, cur_id, relative)
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Select { cond, t, f },
                });
            }
            6 => {
                // EXTRACTELT
                let mut pos = 0;
                let (vec, vec_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let (idx, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let elt_ty = match types.get(vec_ty) {
                    Some(LlvmType::Vector(_, et)) => *et,
                    _ => 0,
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: elt_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: elt_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::ExtractElt { vec, idx },
                });
            }
            7 => {
                // INSERTELT
                let mut pos = 0;
                let (vec, vec_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let elt_raw = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("INSERTELT missing elt".into()))?;
                pos += 1;
                let elt = resolve_rel_val(elt_raw, cur_id, relative);
                let (idx, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: vec_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: vec_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::InsertElt { vec, elt, idx },
                });
            }
            8 => {
                // SHUFFLEVEC
                let mut pos = 0;
                let (v1, v1_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let v2_raw = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("SHUFFLEVEC missing v2".into()))?;
                pos += 1;
                let v2 = resolve_rel_val(v2_raw, cur_id, relative);
                let (mask, mask_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let res_ty = match (types.get(v1_ty), types.get(mask_ty)) {
                    (Some(LlvmType::Vector(_, _)), Some(LlvmType::Vector(_, _))) => v1_ty,
                    _ => v1_ty,
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::ShuffleVec { v1, v2, mask },
                });
            }
            9 | 28 => {
                // CMP / CMP2: [lhs, (opt ty), rhs, pred, (opt fmf)]
                let mut pos = 0;
                let (lhs, lhs_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let rhs_raw = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("CMP missing rhs".into()))?;
                pos += 1;
                let rhs = resolve_rel_val(rhs_raw, cur_id, relative);
                let pred = *rec
                    .ops
                    .get(pos)
                    .ok_or_else(|| DxilError::InvalidBitcode("CMP missing pred".into()))?;
                pos += 1;
                let fmf = rec.ops.get(pos).copied().unwrap_or(0);
                // Find i1 or vector-of-i1 result type
                let res_ty = match types.get(lhs_ty) {
                    Some(LlvmType::Vector(n, _)) => find_vec_i1_type(types, *n).unwrap_or(0),
                    _ => find_i1_type(types).unwrap_or(0),
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Cmp {
                        pred,
                        fmf,
                        lhs,
                        rhs,
                    },
                });
            }
            10 => {
                // RET
                let val = if rec.ops.is_empty() {
                    None
                } else {
                    let mut pos = 0;
                    let (v, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                    Some(v)
                };
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Ret(val),
                });
                cur_bb += 1;
            }
            11 => {
                // BR
                if rec.ops.len() == 1 {
                    insts.push(Inst {
                        ty_id: 0,
                        bb_idx: cur_bb,
                        val_id: None,
                        kind: InstKind::BrUncond(rec.ops[0] as usize),
                        });
                } else if rec.ops.len() >= 3 {
                    let cond = resolve_rel_val(rec.ops[2], cur_id, relative);
                    insts.push(Inst {
                        ty_id: 0,
                        bb_idx: cur_bb,
                        val_id: None,
                        kind: InstKind::BrCond {
                            t: rec.ops[0] as usize,
                            f: rec.ops[1] as usize,
                            cond,
                        },
                        });
                } else {
                    return Err(DxilError::InvalidBitcode("BR truncated".into()));
                }
                cur_bb += 1;
            }
            12 => {
                // SWITCH: [ty_id, cond, default_bb, (val, bb)...]
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("SWITCH truncated".into()));
                }
                let cond = resolve_rel_val(rec.ops[1], cur_id, relative);
                let default_bb = rec.ops[2] as usize;
                let mut cases = Vec::new();
                let mut i = 3;
                while i + 1 < rec.ops.len() {
                    cases.push((rec.ops[i] as usize, rec.ops[i + 1] as usize));
                    i += 2;
                }
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Switch {
                        cond,
                        default_bb,
                        cases,
                    },
                });
                cur_bb += 1;
            }
            15 => {
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Unreachable,
                });
                cur_bb += 1;
            }
            16 => {
                // PHI: [ty_id, (val_svbr, bb)...]
                if rec.ops.is_empty() {
                    return Err(DxilError::InvalidBitcode("PHI empty".into()));
                }
                let ty_id = rec.ops[0] as usize;
                let mut incoming = Vec::new();
                let mut i = 1;
                while i + 1 < rec.ops.len() {
                    let vid = if relative {
                        let delta = decode_signed_vbr(rec.ops[i]);
                        (cur_id as i64 - delta) as usize
                    } else {
                        rec.ops[i] as usize
                    };
                    let bb = rec.ops[i + 1] as usize;
                    incoming.push((vid, bb));
                    i += 2;
                }
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Phi { ty_id, incoming },
                });
            }
            19 => {
                // ALLOCA: [ptr_or_elem_ty, size_ty, size_val, align_flags]
                if rec.ops.len() < 4 {
                    return Err(DxilError::InvalidBitcode("ALLOCA truncated".into()));
                }
                let flags = rec.ops[3];
                let explicit_ty = (flags & 0x40) != 0;
                let inalloca = (flags & 0x20) != 0;
                let align = decode_align(flags);
                let (elem_ty, ptr_ty) = if explicit_ty {
                    let et = rec.ops[0] as usize;
                    let pt = find_ptr_type(types, et, 0).unwrap_or(et);
                    (et, pt)
                } else {
                    let pt = rec.ops[0] as usize;
                    let et = match types.get(pt) {
                        Some(LlvmType::Pointer(e, _)) => *e,
                        _ => pt,
                    };
                    (et, pt)
                };
                let size_val = rec.ops[2] as usize;
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: ptr_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: ptr_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Alloca {
                        elem_ty,
                        size_val,
                        align,
                        inalloca,
                    },
                });
            }
            20 => {
                // LOAD: [ptr, (opt ptr_ty), (opt elem_ty), align, is_volatile]
                let mut pos = 0;
                let (ptr, ptr_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let remaining = rec.ops.len().saturating_sub(pos);
                let (elem_ty, align_raw, is_vol) = if remaining >= 3 {
                    let et = rec.ops[pos] as usize;
                    (Some(et), rec.ops[pos + 1], rec.ops[pos + 2] != 0)
                } else if remaining == 2 {
                    let et = match types.get(ptr_ty) {
                        Some(LlvmType::Pointer(e, _)) => Some(*e),
                        _ => None,
                    };
                    (et, rec.ops[pos], rec.ops[pos + 1] != 0)
                } else {
                    return Err(DxilError::InvalidBitcode("LOAD truncated".into()));
                };
                let res_ty = elem_ty
                    .or_else(|| match types.get(ptr_ty) {
                        Some(LlvmType::Pointer(e, _)) => Some(*e),
                        _ => None,
                    })
                    .unwrap_or(0);
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::Load {
                        ptr,
                        elem_ty,
                        align: decode_align(align_raw),
                        is_volatile: is_vol,
                    },
                });
            }
            24 | 44 => {
                // STORE_OLD / STORE
                let mut pos = 0;
                let (ptr, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let (val, _) = if rec.code == 44 {
                    read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?
                } else {
                    let vr = *rec
                        .ops
                        .get(pos)
                        .ok_or_else(|| DxilError::InvalidBitcode("STORE missing val".into()))?;
                    pos += 1;
                    (resolve_rel_val(vr, cur_id, relative), 0)
                };
                let align_raw = rec.ops.get(pos).copied().unwrap_or(0);
                let is_vol = rec.ops.get(pos + 1).copied().unwrap_or(0) != 0;
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Store {
                        ptr,
                        val,
                        align: decode_align(align_raw),
                        is_volatile: is_vol,
                    },
                });
            }
            26 => {
                // EXTRACTVAL
                let mut pos = 0;
                let (agg, agg_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let indices: Vec<u64> = rec.ops[pos..].to_vec();
                let res_ty = compute_indexed_ty(types, agg_ty, &indices);
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::ExtractVal { agg, indices },
                });
            }
            27 => {
                // INSERTVAL
                let mut pos = 0;
                let (agg, agg_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let (val, _) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let indices: Vec<u64> = rec.ops[pos..].to_vec();
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: agg_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: agg_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::InsertVal { agg, val, indices },
                });
            }
            34 => {
                // CALL: [attr_list_id, ccinfo, (opt fnty), callee, (opt callee_ty), args...]
                if rec.ops.len() < 3 {
                    return Err(DxilError::InvalidBitcode("CALL truncated".into()));
                }
                let _ = rec.ops[0];
                let ccinfo = rec.ops[1];
                let tail = (ccinfo & 1) != 0;
                let must_tail = (ccinfo & 0x4000) != 0;
                let explicit_fnty = (ccinfo & 0x8000) != 0;
                let has_fmf = (ccinfo & 0x2_0000) != 0;
                let _cc = ((ccinfo >> 1) & 0x3FF) as u32;
                let mut pos = 2usize;
                let _ = if has_fmf {
                    let f = rec.ops.get(pos).copied().unwrap_or(0);
                    pos += 1;
                    f
                } else {
                    0
                };
                let explicit_fty = if explicit_fnty {
                    let ft = *rec
                        .ops
                        .get(pos)
                        .ok_or_else(|| DxilError::InvalidBitcode("CALL missing explicit fnty".into()))?
                        as usize;
                    pos += 1;
                    Some(ft)
                } else {
                    None
                };
                let (callee, callee_ty) =
                    read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let fn_ty_id = explicit_fty.unwrap_or_else(|| match types.get(callee_ty) {
                    Some(LlvmType::Pointer(inner, _)) => *inner,
                    _ => callee_ty,
                });
                let (ret_ty, param_tys) = match types.get(fn_ty_id) {
                    Some(LlvmType::Function { ret, params, .. }) => (*ret, params.clone()),
                    _ => (0, Vec::new()),
                };
                let mut args = Vec::with_capacity(rec.ops.len().saturating_sub(pos));
                let mut arg_idx = 0usize;
                while pos < rec.ops.len() {
                    let pty = param_tys.get(arg_idx).copied().unwrap_or(0);
                    if matches!(types.get(pty), Some(LlvmType::Metadata)) {
                        let raw = rec.ops[pos];
                        pos += 1;
                        let md_ref = if raw == 0 {
                            None
                        } else {
                            Some((raw - 1) as usize)
                        };
                        args.push((CallArg::Metadata(md_ref), pty));
                    } else if pty != 0 {
                        // Fixed parameters are encoded as a bare value (LLVM
                        // `getValue`): forward references do NOT carry an
                        // inline type because the parameter type is known.
                        let raw = *rec.ops.get(pos).ok_or_else(|| {
                            DxilError::InvalidBitcode("CALL missing fixed arg".into())
                        })?;
                        pos += 1;
                        let av = resolve_rel_val(raw, cur_id, relative);
                        args.push((CallArg::Value(av), pty));
                    } else {
                        let (av, aty) =
                            read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                        args.push((CallArg::Value(av), aty));
                    }
                    arg_idx += 1;
                }
                let is_void = matches!(types.get(ret_ty), Some(LlvmType::Void) | None);
                let val_id = if is_void {
                    None
                } else {
                    let vid = cur_id;
                    local_values.push(ValueEntry {
                        ty_id: ret_ty,
                        name: None,
                        kind: GlobalValKind::Inst,
                    });
                    Some(vid)
                };
                insts.push(Inst {
                    ty_id: ret_ty,
                    bb_idx: cur_bb,
                    val_id,
                    kind: InstKind::Call {
                        tail,
                        must_tail,
                        callee,
                        args,
                    },
                });
            }
            36 => {
                // FENCE: [ordering, synch_scope]
                let ordering = rec.ops.first().copied().unwrap_or(0);
                let synch_scope = rec.ops.get(1).copied().unwrap_or(1);
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Fence {
                        ordering,
                        synch_scope,
                    },
                });
            }
            38 => {
                // ATOMICRMW: [ptr, (opt ty), val, op, is_vol, ordering, synch_scope]
                let mut pos = 0;
                let (ptr, ptr_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let val_raw = rec.ops.get(pos).copied().unwrap_or(0);
                pos += 1;
                let val = resolve_rel_val(val_raw, cur_id, relative);
                let op = rec.ops.get(pos).copied().unwrap_or(0);
                let is_volatile = rec.ops.get(pos + 1).copied().unwrap_or(0) != 0;
                let ordering = rec.ops.get(pos + 2).copied().unwrap_or(0);
                let synch_scope = rec.ops.get(pos + 3).copied().unwrap_or(1);
                let res_ty = match types.get(ptr_ty) {
                    Some(LlvmType::Pointer(e, _)) => *e,
                    _ => 0,
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::AtomicRmw {
                        ptr,
                        val,
                        op,
                        is_volatile,
                        ordering,
                        synch_scope,
                    },
                });
            }
            42 => {
                // CMPXCHG
                let mut pos = 0;
                let (ptr, ptr_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let (cmp, cmp_ty) = read_val_and_ty(&rec.ops, &mut pos, cur_id, &local_values)?;
                let new_raw = rec.ops.get(pos).copied().unwrap_or(0);
                pos += 1;
                let new_val = resolve_rel_val(new_raw, cur_id, relative);
                let is_volatile = rec.ops.get(pos).copied().unwrap_or(0) != 0;
                let succ_ord = rec.ops.get(pos + 1).copied().unwrap_or(0);
                let synch_scope = rec.ops.get(pos + 2).copied().unwrap_or(1);
                let fail_ord = rec.ops.get(pos + 3).copied().unwrap_or(succ_ord);
                let is_weak = rec.ops.get(pos + 4).copied().unwrap_or(0) != 0;
                let _ = cmp_ty;
                let res_ty = match types.get(ptr_ty) {
                    Some(LlvmType::Pointer(e, _)) => *e,
                    _ => 0,
                };
                let vid = cur_id;
                local_values.push(ValueEntry {
                    ty_id: res_ty,
                    name: None,
                    kind: GlobalValKind::Inst,
                });
                insts.push(Inst {
                    ty_id: res_ty,
                    bb_idx: cur_bb,
                    val_id: Some(vid),
                    kind: InstKind::CmpXchg {
                        ptr,
                        cmp,
                        new_val,
                        is_volatile,
                        succ_ord,
                        fail_ord,
                        synch_scope,
                        is_weak,
                    },
                });
            }
            other => {
                insts.push(Inst {
                    ty_id: 0,
                    bb_idx: cur_bb,
                    val_id: None,
                    kind: InstKind::Opaque(other),
                });
            }
        }
    }

    for (vid, nm) in val_names {
        if vid >= mod_len {
            if let Some(entry) = local_values.get_mut(vid - mod_len) {
                entry.name = Some(nm);
            }
        }
    }

    Ok(FunctionDef {
        fn_val_id,
        num_blocks: num_blocks.max(cur_bb),
        bb_names,
        insts,
        local_values,
    })
}

fn find_i1_type(types: &[LlvmType]) -> Option<usize> {
    types
        .iter()
        .position(|t| matches!(t, LlvmType::Integer(1)))
}

fn find_vec_i1_type(types: &[LlvmType], count: u64) -> Option<usize> {
    let i1_ty = find_i1_type(types)?;
    types
        .iter()
        .position(|t| matches!(t, LlvmType::Vector(n, e) if *n == count && *e == i1_ty))
}

fn find_ptr_type(types: &[LlvmType], elem: usize, addrspace: u32) -> Option<usize> {
    types
        .iter()
        .position(|t| matches!(t, LlvmType::Pointer(e, as_) if *e == elem && *as_ == addrspace))
}

fn compute_indexed_ty(types: &[LlvmType], mut ty: usize, indices: &[u64]) -> usize {
    for &idx in indices {
        ty = match types.get(ty) {
            Some(LlvmType::Array(_, et)) | Some(LlvmType::Vector(_, et)) => *et,
            Some(LlvmType::StructAnon { fields, .. })
            | Some(LlvmType::StructNamed { fields, .. }) => {
                fields.get(idx as usize).copied().unwrap_or(ty)
            }
            _ => ty,
        };
    }
    ty
}

fn compute_gep_result_ty(
    types: &[LlvmType],
    ptr_ty: usize,
    explicit_elem_ty: Option<usize>,
    indices: &[usize],
    mod_values: &[ValueEntry],
    local_values: &[ValueEntry],
) -> usize {
    let addrspace = match types.get(ptr_ty) {
        Some(LlvmType::Pointer(_, a)) => *a,
        _ => 0,
    };
    let mut cur = explicit_elem_ty.unwrap_or_else(|| match types.get(ptr_ty) {
        Some(LlvmType::Pointer(e, _)) => *e,
        _ => ptr_ty,
    });
    for &idx_val in indices.iter().skip(1) {
        let entry = if idx_val < mod_values.len() {
            mod_values.get(idx_val)
        } else {
            local_values.get(idx_val - mod_values.len())
        };
        cur = match types.get(cur) {
            Some(LlvmType::Array(_, et)) | Some(LlvmType::Vector(_, et)) => *et,
            Some(LlvmType::StructAnon { fields, .. })
            | Some(LlvmType::StructNamed { fields, .. }) => {
                let fi = match entry.map(|e| &e.kind) {
                    Some(GlobalValKind::Constant(ConstantExpr::Int64(v))) => *v as usize,
                    Some(GlobalValKind::Constant(ConstantExpr::Null)) => 0,
                    _ => 0,
                };
                fields.get(fi).copied().unwrap_or(cur)
            }
            _ => cur,
        };
    }
    find_ptr_type(types, cur, addrspace).unwrap_or(ptr_ty)
}

impl BitcodeModule {
    /// Decodes a parsed LLVM 3.7 `Bitstream` into a structured `BitcodeModule`.
    pub fn decode(bs: &Bitstream) -> Result<Self, DxilError> {
        let blockinfo = collect_blockinfo_abbrevs(bs);
        let mod_blk = bs
            .find_block(BLOCK_MODULE)
            .ok_or_else(|| DxilError::InvalidBitcode("missing MODULE_BLOCK (id 8)".into()))?;
        let mod_abbrevs = block_abbrev_table(mod_blk, &blockinfo);

        let mut version = 0u64;
        let mut triple = String::new();
        let mut datalayout = String::new();
        let mut types = Vec::new();
        let mut attr_groups = BTreeMap::new();
        let mut attr_lists = Vec::new();
        let mut values = Vec::new();
        let mut metadata = Vec::new();
        let mut named_md = Vec::new();
        let mut fn_body_blocks = Vec::new();

        // First pass: types, attributes, version, triple, datalayout.
        for item in &mod_blk.items {
            match item {
                BlockItem::Record(rec) => match rec.code {
                    1 => version = rec.ops.first().copied().unwrap_or(0),
                    2 => triple = rec_string_with_abbrevs(rec, &mod_abbrevs, 0),
                    3 => datalayout = rec_string_with_abbrevs(rec, &mod_abbrevs, 0),
                    _ => {}
                },
                BlockItem::SubBlock(sub) => match sub.id {
                    BLOCK_TYPE_NEW => types = decode_type_block(sub, &blockinfo)?,
                    BLOCK_PARAMATTR_GROUP => attr_groups = decode_paramattr_group_block(sub),
                    BLOCK_PARAMATTR => attr_lists = decode_paramattr_block(sub),
                    _ => {}
                },
                _ => {}
            }
        }

        // Second pass: module-level globals & functions (preserving exact value ID order).
        for rec in mod_blk.records() {
            match rec.code {
                7 => {
                    // GLOBALVAR: [ptr_or_elem_ty, isconst_flags, init_id, linkage, align, ...]
                    if rec.ops.len() < 4 {
                        return Err(DxilError::InvalidBitcode("GLOBALVAR truncated".into()));
                    }
                    let raw_ty = rec.ops[0] as usize;
                    let flags = rec.ops[1];
                    let is_const = (flags & 1) != 0;
                    let explicit_ty = (flags & 2) != 0;
                    let addr_space = (flags >> 2) as u32;
                    let (elem_ty_id, ty_id) = if explicit_ty {
                        let pt = find_ptr_type(&types, raw_ty, addr_space).unwrap_or(raw_ty);
                        (raw_ty, pt)
                    } else {
                        let et = match types.get(raw_ty) {
                            Some(LlvmType::Pointer(e, _)) => *e,
                            _ => raw_ty,
                        };
                        (et, raw_ty)
                    };
                    let init_id = if rec.ops[2] == 0 {
                        None
                    } else {
                        Some((rec.ops[2] - 1) as usize)
                    };
                    let linkage = rec.ops[3];
                    let align = rec.ops.get(4).map(|&a| decode_align(a)).unwrap_or(0);
                    values.push(ValueEntry {
                        ty_id,
                        name: None,
                        kind: GlobalValKind::GlobalVar {
                            elem_ty_id,
                            is_const,
                            addr_space,
                            init_id,
                            linkage,
                            align,
                        },
                    });
                }
                8 => {
                    // FUNCTION: [type_id, cc, is_proto, linkage, param_attr, ...]
                    if rec.ops.len() < 4 {
                        return Err(DxilError::InvalidBitcode("MODULE FUNCTION truncated".into()));
                    }
                    let raw_ty = rec.ops[0] as usize;
                    let (fn_ty_id, ptr_ty_id) = match types.get(raw_ty) {
                        Some(LlvmType::Pointer(inner, _)) => (*inner, raw_ty),
                        _ => (raw_ty, find_ptr_type(&types, raw_ty, 0).unwrap_or(raw_ty)),
                    };
                    let is_proto = rec.ops[2] != 0;
                    let _ = (rec.ops[1], rec.ops[3]);
                    let attr_list_id = rec.ops.get(4).copied().unwrap_or(0) as usize;
                    values.push(ValueEntry {
                        ty_id: ptr_ty_id,
                        name: None,
                        kind: GlobalValKind::Function {
                            fn_ty_id,
                            is_proto,
                            attr_list_id,
                        },
                    });
                }
                _ => {}
            }
        }

        // Third pass: constants, metadata, symtab, collect function bodies.
        let mut symtab_entries = Vec::new();
        for item in &mod_blk.items {
            if let BlockItem::SubBlock(sub) = item {
                match sub.id {
                    BLOCK_CONSTANTS => decode_constants_block(sub, &types, &mut values)?,
                    BLOCK_METADATA => {
                        decode_metadata_block(sub, &blockinfo, &mut metadata, &mut named_md)
                    }
                    BLOCK_VALUE_SYMTAB => {
                        let (vs, _) = decode_value_symtab(sub, &blockinfo);
                        symtab_entries = vs;
                    }
                    BLOCK_FUNCTION => fn_body_blocks.push(sub),
                    _ => {}
                }
            }
        }

        for (vid, nm) in symtab_entries {
            if let Some(entry) = values.get_mut(vid) {
                entry.name = Some(nm);
            }
        }

        // Fourth pass: decode function bodies matching non-prototype functions in order.
        let non_proto_ids: Vec<usize> = values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| match v.kind {
                GlobalValKind::Function { is_proto: false, .. } => Some(i),
                _ => None,
            })
            .collect();

        let relative = version >= 1;
        let mut functions = Vec::with_capacity(fn_body_blocks.len());
        for (idx, blk) in fn_body_blocks.into_iter().enumerate() {
            let fn_val_id = *non_proto_ids.get(idx).ok_or_else(|| {
                DxilError::InvalidBitcode(
                    "more FUNCTION_BLOCKs than non-prototype function declarations".into(),
                )
            })?;
            functions.push(decode_function_block(
                blk, fn_val_id, &types, &values, &blockinfo, relative,
            )?);
        }

        Ok(Self {
            version,
            triple,
            datalayout,
            types,
            attr_groups,
            attr_lists,
            values,
            metadata,
            named_md,
            functions,
        })
    }

    /// Formats an LLVM type ID as LLVM 3.7 IR text.
    fn fmt_type(&self, ty_id: usize) -> String {
        self.fmt_type_depth(ty_id, 0)
    }

    fn fmt_type_depth(&self, ty_id: usize, depth: usize) -> String {
        if depth > 16 {
            return "opaque".into();
        }
        let Some(ty) = self.types.get(ty_id) else {
            return "void".into();
        };
        match ty {
            LlvmType::Void => "void".into(),
            LlvmType::Half => "half".into(),
            LlvmType::Float => "float".into(),
            LlvmType::Double => "double".into(),
            LlvmType::X86Fp80 => "x86_fp80".into(),
            LlvmType::Fp128 => "fp128".into(),
            LlvmType::PpcFp128 => "ppc_fp128".into(),
            LlvmType::Label => "label".into(),
            LlvmType::Metadata => "metadata".into(),
            LlvmType::Opaque => "opaque".into(),
            LlvmType::Integer(w) => format!("i{w}"),
            LlvmType::Pointer(elem, addrspace) => {
                let inner = self.fmt_type_depth(*elem, depth + 1);
                if *addrspace == 0 {
                    format!("{inner}*")
                } else {
                    format!("{inner} addrspace({addrspace})*")
                }
            }
            LlvmType::Array(n, elem) => {
                format!("[{n} x {}]", self.fmt_type_depth(*elem, depth + 1))
            }
            LlvmType::Vector(n, elem) => {
                format!("<{n} x {}>", self.fmt_type_depth(*elem, depth + 1))
            }
            LlvmType::StructAnon { packed, fields } => {
                let body: Vec<String> = fields
                    .iter()
                    .map(|&f| self.fmt_type_depth(f, depth + 1))
                    .collect();
                if *packed {
                    format!("<{{ {} }}>", body.join(", "))
                } else if body.is_empty() {
                    "{}".into()
                } else {
                    format!("{{ {} }}", body.join(", "))
                }
            }
            LlvmType::StructNamed { name, .. } => fmt_llvm_ident('%', name),
            LlvmType::Function {
                is_vararg,
                ret,
                params,
            } => {
                let r = self.fmt_type_depth(*ret, depth + 1);
                let mut ps: Vec<String> = params
                    .iter()
                    .map(|&p| self.fmt_type_depth(p, depth + 1))
                    .collect();
                if *is_vararg {
                    ps.push("...".into());
                }
                format!("{r} ({})", ps.join(", "))
            }
        }
    }

    fn fmt_const(&self, ty_id: usize, ce: &ConstantExpr, local_vals: &[ValueEntry]) -> String {
        match ce {
            ConstantExpr::Null => match self.types.get(ty_id) {
                Some(LlvmType::Integer(_)) => "0".into(),
                Some(LlvmType::Pointer(_, _)) => "null".into(),
                Some(LlvmType::Half) | Some(LlvmType::Float) | Some(LlvmType::Double) => {
                    "0.000000e+00".into()
                }
                _ => "zeroinitializer".into(),
            },
            ConstantExpr::Undef => "undef".into(),
            ConstantExpr::Int64(v) => match self.types.get(ty_id) {
                Some(LlvmType::Integer(1)) => {
                    if *v != 0 {
                        "true".into()
                    } else {
                        "false".into()
                    }
                }
                _ => v.to_string(),
            },
            ConstantExpr::Int(bytes) => {
                let mut b = [0u8; 8];
                let n = bytes.len().min(8);
                b[..n].copy_from_slice(&bytes[..n]);
                i64::from_le_bytes(b).to_string()
            }
            ConstantExpr::FloatBits(bits) => match self.types.get(ty_id) {
                Some(LlvmType::Float) => fmt_f32_llvm(f32::from_bits(*bits as u32)),
                Some(LlvmType::Double) => fmt_f64_llvm(f64::from_bits(*bits)),
                Some(LlvmType::Half) => format!("0xH{:04X}", (*bits as u16)),
                _ => format!("0x{bits:016X}"),
            },
            ConstantExpr::Bytes(bytes) => match self.types.get(ty_id) {
                Some(LlvmType::Array(n, et)) => {
                    if matches!(self.types.get(*et), Some(LlvmType::Integer(8))) {
                        format!("c\"{}\"", escape_llvm_bytes(bytes))
                    } else {
                        self.fmt_data_seq(*n as usize, *et, bytes)
                    }
                }
                Some(LlvmType::Vector(n, et)) => {
                    let inner = self.fmt_data_seq_inner(*n as usize, *et, bytes);
                    format!("<{inner}>")
                }
                _ => format!("c\"{}\"", escape_llvm_bytes(bytes)),
            },
            ConstantExpr::Aggregate(elts) => match self.types.get(ty_id) {
                Some(LlvmType::StructAnon { packed, fields })
                | Some(LlvmType::StructNamed { packed, fields, .. }) => {
                    let parts: Vec<String> = elts
                        .iter()
                        .enumerate()
                        .map(|(i, &vid)| {
                            let fty = fields.get(i).copied().unwrap_or(0);
                            format!(
                                "{} {}",
                                self.fmt_type(fty),
                                self.fmt_val_ref(vid, local_vals, &HashMap::new())
                            )
                        })
                        .collect();
                    if *packed {
                        format!("<{{ {} }}>", parts.join(", "))
                    } else {
                        format!("{{ {} }}", parts.join(", "))
                    }
                }
                Some(LlvmType::Array(_, et)) => {
                    let parts: Vec<String> = elts
                        .iter()
                        .map(|&vid| {
                            format!(
                                "{} {}",
                                self.fmt_type(*et),
                                self.fmt_val_ref(vid, local_vals, &HashMap::new())
                            )
                        })
                        .collect();
                    format!("[{}]", parts.join(", "))
                }
                Some(LlvmType::Vector(_, et)) => {
                    let parts: Vec<String> = elts
                        .iter()
                        .map(|&vid| {
                            format!(
                                "{} {}",
                                self.fmt_type(*et),
                                self.fmt_val_ref(vid, local_vals, &HashMap::new())
                            )
                        })
                        .collect();
                    format!("<{}>", parts.join(", "))
                }
                _ => "undef".into(),
            },
            ConstantExpr::Cast {
                opcode,
                val,
                dest_ty,
            } => {
                let src_ty = get_val_ty(*val, &self.values, local_vals).unwrap_or(0);
                format!(
                    "{} ({} {} to {})",
                    cast_op_name(*opcode),
                    self.fmt_type(src_ty),
                    self.fmt_val_ref(*val, local_vals, &HashMap::new()),
                    self.fmt_type(*dest_ty)
                )
            }
            ConstantExpr::BinOp { opcode, lhs, rhs } => {
                let op_name = binop_name(*opcode, ty_id, &self.types);
                format!(
                    "{op_name} ({t} {l}, {t} {r})",
                    t = self.fmt_type(ty_id),
                    l = self.fmt_val_ref(*lhs, local_vals, &HashMap::new()),
                    r = self.fmt_val_ref(*rhs, local_vals, &HashMap::new()),
                )
            }
            ConstantExpr::Gep {
                inbounds,
                elem_ty,
                ops,
            } => {
                let ib = if *inbounds { " inbounds" } else { "" };
                let Some(&ptr) = ops.first() else {
                    return "undef".into();
                };
                let ptr_ty = get_val_ty(ptr, &self.values, local_vals).unwrap_or(0);
                let et = elem_ty.unwrap_or_else(|| match self.types.get(ptr_ty) {
                    Some(LlvmType::Pointer(e, _)) => *e,
                    _ => ptr_ty,
                });
                let mut args = vec![
                    self.fmt_type(et),
                    format!(
                        "{} {}",
                        self.fmt_type(ptr_ty),
                        self.fmt_val_ref(ptr, local_vals, &HashMap::new())
                    ),
                ];
                for &idx in &ops[1..] {
                    let it = get_val_ty(idx, &self.values, local_vals).unwrap_or(0);
                    args.push(format!(
                        "{} {}",
                        self.fmt_type(it),
                        self.fmt_val_ref(idx, local_vals, &HashMap::new())
                    ));
                }
                format!("getelementptr{ib} ({})", args.join(", "))
            }
            ConstantExpr::Select { cond, t, f } => {
                let ct = get_val_ty(*cond, &self.values, local_vals).unwrap_or(0);
                let tt = get_val_ty(*t, &self.values, local_vals).unwrap_or(0);
                let ft = get_val_ty(*f, &self.values, local_vals).unwrap_or(0);
                format!(
                    "select ({} {}, {} {}, {} {})",
                    self.fmt_type(ct),
                    self.fmt_val_ref(*cond, local_vals, &HashMap::new()),
                    self.fmt_type(tt),
                    self.fmt_val_ref(*t, local_vals, &HashMap::new()),
                    self.fmt_type(ft),
                    self.fmt_val_ref(*f, local_vals, &HashMap::new()),
                )
            }
            ConstantExpr::ExtractElt { vec, idx } => {
                let vt = get_val_ty(*vec, &self.values, local_vals).unwrap_or(0);
                let it = get_val_ty(*idx, &self.values, local_vals).unwrap_or(0);
                format!(
                    "extractelement ({} {}, {} {})",
                    self.fmt_type(vt),
                    self.fmt_val_ref(*vec, local_vals, &HashMap::new()),
                    self.fmt_type(it),
                    self.fmt_val_ref(*idx, local_vals, &HashMap::new()),
                )
            }
            ConstantExpr::InsertElt { vec, elt, idx } => {
                let vt = get_val_ty(*vec, &self.values, local_vals).unwrap_or(0);
                let et = get_val_ty(*elt, &self.values, local_vals).unwrap_or(0);
                let it = get_val_ty(*idx, &self.values, local_vals).unwrap_or(0);
                format!(
                    "insertelement ({} {}, {} {}, {} {})",
                    self.fmt_type(vt),
                    self.fmt_val_ref(*vec, local_vals, &HashMap::new()),
                    self.fmt_type(et),
                    self.fmt_val_ref(*elt, local_vals, &HashMap::new()),
                    self.fmt_type(it),
                    self.fmt_val_ref(*idx, local_vals, &HashMap::new()),
                )
            }
            ConstantExpr::ShuffleVec { v1, v2, mask } => {
                let vt = get_val_ty(*v1, &self.values, local_vals).unwrap_or(0);
                let mt = get_val_ty(*mask, &self.values, local_vals).unwrap_or(0);
                format!(
                    "shufflevector ({} {}, {} {}, {} {})",
                    self.fmt_type(vt),
                    self.fmt_val_ref(*v1, local_vals, &HashMap::new()),
                    self.fmt_type(vt),
                    self.fmt_val_ref(*v2, local_vals, &HashMap::new()),
                    self.fmt_type(mt),
                    self.fmt_val_ref(*mask, local_vals, &HashMap::new()),
                )
            }
            ConstantExpr::Cmp {
                pred, lhs, rhs, ..
            } => {
                let lt = get_val_ty(*lhs, &self.values, local_vals).unwrap_or(0);
                let is_fp = is_fp_type(lt, &self.types);
                let (kw, pname) = if is_fp {
                    ("fcmp", fcmp_pred_name(*pred))
                } else {
                    ("icmp", icmp_pred_name(*pred))
                };
                format!(
                    "{kw} {pname} ({t} {l}, {t} {r})",
                    t = self.fmt_type(lt),
                    l = self.fmt_val_ref(*lhs, local_vals, &HashMap::new()),
                    r = self.fmt_val_ref(*rhs, local_vals, &HashMap::new()),
                )
            }
        }
    }

    fn fmt_data_seq(&self, count: usize, elem_ty: usize, bytes: &[u8]) -> String {
        format!("[{}]", self.fmt_data_seq_inner(count, elem_ty, bytes))
    }

    fn fmt_data_seq_inner(&self, count: usize, elem_ty: usize, bytes: &[u8]) -> String {
        let mut parts = Vec::with_capacity(count);
        let tname = self.fmt_type(elem_ty);
        match self.types.get(elem_ty) {
            Some(LlvmType::Integer(32)) => {
                for i in 0..count {
                    let off = i * 4;
                    let v = bytes
                        .get(off..off + 4)
                        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i32)
                        .unwrap_or(0);
                    parts.push(format!("{tname} {v}"));
                }
            }
            Some(LlvmType::Integer(16)) => {
                for i in 0..count {
                    let off = i * 2;
                    let v = bytes
                        .get(off..off + 2)
                        .map(|s| u16::from_le_bytes([s[0], s[1]]) as i16)
                        .unwrap_or(0);
                    parts.push(format!("{tname} {v}"));
                }
            }
            Some(LlvmType::Integer(64)) => {
                for i in 0..count {
                    let off = i * 8;
                    let v = bytes
                        .get(off..off + 8)
                        .map(|s| {
                            u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
                                as i64
                        })
                        .unwrap_or(0);
                    parts.push(format!("{tname} {v}"));
                }
            }
            Some(LlvmType::Float) => {
                for i in 0..count {
                    let off = i * 4;
                    let v = bytes
                        .get(off..off + 4)
                        .map(|s| f32::from_bits(u32::from_le_bytes([s[0], s[1], s[2], s[3]])))
                        .unwrap_or(0.0);
                    parts.push(format!("{tname} {}", fmt_f32_llvm(v)));
                }
            }
            Some(LlvmType::Double) => {
                for i in 0..count {
                    let off = i * 8;
                    let v = bytes
                        .get(off..off + 8)
                        .map(|s| {
                            f64::from_bits(u64::from_le_bytes([
                                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                            ]))
                        })
                        .unwrap_or(0.0);
                    parts.push(format!("{tname} {}", fmt_f64_llvm(v)));
                }
            }
            _ => {
                for i in 0..count {
                    let v = bytes.get(i).copied().unwrap_or(0);
                    parts.push(format!("{tname} {v}"));
                }
            }
        }
        parts.join(", ")
    }

    fn fmt_val_ref(
        &self,
        vid: usize,
        local_vals: &[ValueEntry],
        local_names: &HashMap<usize, String>,
    ) -> String {
        if let Some(nm) = local_names.get(&vid) {
            return nm.clone();
        }
        if vid < self.values.len() {
            let e = &self.values[vid];
            return match &e.kind {
                GlobalValKind::Constant(ce) => self.fmt_const(e.ty_id, ce, local_vals),
                GlobalValKind::GlobalVar { .. } | GlobalValKind::Function { .. } => {
                    if let Some(nm) = &e.name {
                        fmt_llvm_ident('@', nm)
                    } else {
                        format!("@{vid}")
                    }
                }
                _ => "undef".into(),
            };
        }
        let lidx = vid - self.values.len();
        if let Some(e) = local_vals.get(lidx) {
            match &e.kind {
                GlobalValKind::Constant(ce) => self.fmt_const(e.ty_id, ce, local_vals),
                _ => {
                    if let Some(nm) = &e.name {
                        fmt_llvm_ident('%', nm)
                    } else {
                        format!("%{lidx}")
                    }
                }
            }
        } else {
            format!("%{lidx}")
        }
    }

    fn fmt_md_node(&self, md_id: usize) -> String {
        match self.metadata.get(md_id) {
            Some(MdNodeKind::String(s)) => format!("!\"{}\"", escape_llvm_str(s)),
            Some(MdNodeKind::Value { ty_id, val_id }) => format!(
                "{} {}",
                self.fmt_type(*ty_id),
                self.fmt_val_ref(*val_id, &[], &HashMap::new())
            ),
            Some(MdNodeKind::Tuple { .. }) => format!("!{md_id}"),
            Some(MdNodeKind::Unsupported) | None => "null".into(),
        }
    }

    fn fmt_md_def(&self, md_id: usize, node: &MdNodeKind) -> Option<String> {
        let MdNodeKind::Tuple { distinct, ops } = node else {
            return None;
        };
        let mut parts = Vec::with_capacity(ops.len());
        for opt in ops {
            match opt {
                None => parts.push("null".into()),
                Some(ref_id) => parts.push(self.fmt_md_node(*ref_id)),
            }
        }
        let prefix = if *distinct { "distinct " } else { "" };
        Some(format!("!{md_id} = {prefix}!{{{}}}", parts.join(", ")))
    }

    fn attr_group_ref(&self, attr_list_id: usize) -> Option<u64> {
        if attr_list_id == 0 {
            return None;
        }
        let list = self.attr_lists.get(attr_list_id - 1)?;
        for &gid in list {
            if let Some(g) = self.attr_groups.get(&gid) {
                if g.slot_index == u64::MAX || g.slot_index == u32::MAX as u64 {
                    return Some(gid);
                }
            }
        }
        None
    }

    /// Emits LLVM 3.7 assembly text (`.ll`) matching DXC disassembly conventions.
    pub fn to_llvm_ir_text(&self) -> Result<String, DxilError> {
        let mut out = String::with_capacity(4096);
        if !self.datalayout.is_empty() {
            let _ = writeln!(out, "target datalayout = \"{}\"", self.datalayout);
        }
        if !self.triple.is_empty() {
            let _ = writeln!(out, "target triple = \"{}\"", self.triple);
        }
        out.push('\n');

        // 1) Named struct type definitions.
        for ty in &self.types {
            if let LlvmType::StructNamed {
                name,
                packed,
                opaque,
                fields,
            } = ty
            {
                let ident = fmt_llvm_ident('%', name);
                if *opaque {
                    let _ = writeln!(out, "{ident} = type opaque");
                } else {
                    let fs: Vec<String> = fields.iter().map(|&f| self.fmt_type(f)).collect();
                    if *packed {
                        let _ = writeln!(out, "{ident} = type <{{ {} }}>", fs.join(", "));
                    } else if fs.is_empty() {
                        let _ = writeln!(out, "{ident} = type {{}}");
                    } else {
                        let _ = writeln!(out, "{ident} = type {{ {} }}", fs.join(", "));
                    }
                }
            }
        }
        out.push('\n');

        // 2) Global variables.
        for (vid, entry) in self.values.iter().enumerate() {
            if let GlobalValKind::GlobalVar {
                elem_ty_id,
                is_const,
                addr_space,
                init_id,
                linkage,
                align,
                ..
            } = entry.kind
            {
                let name = entry
                    .name
                    .as_deref()
                    .map(|n| fmt_llvm_ident('@', n))
                    .unwrap_or_else(|| format!("@{vid}"));
                let lkw = linkage_keyword(linkage);
                let askw = if addr_space != 0 {
                    format!("addrspace({addr_space}) ")
                } else {
                    String::new()
                };
                let ckw = if is_const { "constant" } else { "global" };
                let init = init_id
                    .map(|id| self.fmt_val_ref(id, &[], &HashMap::new()))
                    .unwrap_or_else(|| "undef".into());
                let al = if align != 0 {
                    format!(", align {align}")
                } else {
                    String::new()
                };
                let _ = writeln!(
                    out,
                    "{name} = {lkw}{askw}{ckw} {} {init}{al}",
                    self.fmt_type(elem_ty_id)
                );
            }
        }

        // 3) Function definitions.
        let mut fn_by_id: HashMap<usize, &FunctionDef> = HashMap::new();
        for f in &self.functions {
            fn_by_id.insert(f.fn_val_id, f);
        }

        for fdef in &self.functions {
            let entry = &self.values[fdef.fn_val_id];
            let GlobalValKind::Function {
                fn_ty_id,
                attr_list_id,
                ..
            } = entry.kind
            else {
                continue;
            };
            let (ret_ty, param_tys, is_vararg) = match self.types.get(fn_ty_id) {
                Some(LlvmType::Function {
                    ret,
                    params,
                    is_vararg,
                }) => (*ret, params.clone(), *is_vararg),
                _ => continue,
            };
            let fname = entry
                .name
                .as_deref()
                .map(|n| fmt_llvm_ident('@', n))
                .unwrap_or_else(|| format!("@{}", fdef.fn_val_id));

            // Assign exact sequential SSA names for unnamed params, blocks, and instructions.
            let mut local_names: HashMap<usize, String> = HashMap::new();
            let mut next_num = 0usize;
            let mut param_strs = Vec::new();
            for (pi, &pty) in param_tys.iter().enumerate() {
                let vid = self.values.len() + pi;
                let pname = if let Some(nm) = fdef.local_values.get(pi).and_then(|v| v.name.as_ref()) {
                    fmt_llvm_ident('%', nm)
                } else {
                    let s = format!("%{next_num}");
                    next_num += 1;
                    s
                };
                local_names.insert(vid, pname.clone());
                param_strs.push(format!("{} {pname}", self.fmt_type(pty)));
            }
            if is_vararg {
                param_strs.push("...".into());
            }

            let mut bb_labels: HashMap<usize, String> = HashMap::new();
            let mut inst_by_bb: BTreeMap<usize, Vec<&Inst>> = BTreeMap::new();
            for inst in &fdef.insts {
                inst_by_bb.entry(inst.bb_idx).or_default().push(inst);
            }
            let total_bbs = fdef.num_blocks.max(
                inst_by_bb.keys().last().map(|&k| k + 1).unwrap_or(1),
            );
            for bb in 0..total_bbs {
                if let Some(nm) = fdef.bb_names.get(&bb) {
                    bb_labels.insert(bb, nm.clone());
                } else {
                    bb_labels.insert(bb, next_num.to_string());
                    next_num += 1;
                }
                if let Some(list) = inst_by_bb.get(&bb) {
                    for inst in list {
                        if let Some(vid) = inst.val_id {
                            let lidx = vid.saturating_sub(self.values.len());
                            let name = if let Some(nm) =
                                fdef.local_values.get(lidx).and_then(|v| v.name.as_ref())
                            {
                                fmt_llvm_ident('%', nm)
                            } else {
                                let s = format!("%{next_num}");
                                next_num += 1;
                                s
                            };
                            local_names.insert(vid, name);
                        }
                    }
                }
            }

            let attr_suffix = self
                .attr_group_ref(attr_list_id)
                .map(|gid| format!(" #{gid}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "\ndefine {} {fname}({}){attr_suffix} {{",
                self.fmt_type(ret_ty),
                param_strs.join(", ")
            );

            for bb in 0..total_bbs {
                if bb > 0 {
                    let lbl = bb_labels
                        .get(&bb)
                        .map(|s| s.as_str())
                        .unwrap_or("0");
                    if fdef.bb_names.contains_key(&bb) {
                        let _ = writeln!(out, "{lbl}:");
                    } else {
                        let _ = writeln!(out, "\n; <label>:{lbl}");
                    }
                }
                if let Some(list) = inst_by_bb.get(&bb) {
                    for inst in list {
                        if let Some(line) =
                            self.fmt_inst(inst, &fdef.local_values, &local_names, &bb_labels)
                        {
                            let _ = writeln!(out, "  {line}");
                        }
                    }
                }
            }
            out.push_str("}\n");
        }

        out.push('\n');

        // 4) Function declarations (prototypes).
        for (vid, entry) in self.values.iter().enumerate() {
            if let GlobalValKind::Function {
                fn_ty_id,
                is_proto: true,
                attr_list_id,
                ..
            } = entry.kind
            {
                let (ret_ty, param_tys, is_vararg) = match self.types.get(fn_ty_id) {
                    Some(LlvmType::Function {
                        ret,
                        params,
                        is_vararg,
                    }) => (*ret, params, *is_vararg),
                    _ => continue,
                };
                let fname = entry
                    .name
                    .as_deref()
                    .map(|n| fmt_llvm_ident('@', n))
                    .unwrap_or_else(|| format!("@{vid}"));
                let mut ps: Vec<String> = param_tys.iter().map(|&p| self.fmt_type(p)).collect();
                if is_vararg {
                    ps.push("...".into());
                }
                let attr_suffix = self
                    .attr_group_ref(attr_list_id)
                    .map(|gid| format!(" #{gid}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "declare {} {fname}({}){attr_suffix}",
                    self.fmt_type(ret_ty),
                    ps.join(", ")
                );
            }
        }

        // 5) Attribute groups (function-level only: slot_index == u32::MAX / u64::MAX).
        out.push('\n');
        for (gid, grp) in &self.attr_groups {
            let is_fn_attr = grp.slot_index == u32::MAX as u64 || grp.slot_index == u64::MAX;
            if is_fn_attr && !grp.text.is_empty() {
                let _ = writeln!(out, "attributes #{gid} = {{ {} }}", grp.text);
            }
        }

        // 6) Named metadata & numbered tuple metadata nodes.
        out.push('\n');
        for nmd in &self.named_md {
            if nmd.name.starts_with("llvm.dbg.") {
                continue;
            }
            let refs: Vec<String> = nmd.nodes.iter().map(|&id| format!("!{id}")).collect();
            let _ = writeln!(out, "!{} = !{{{}}}", nmd.name, refs.join(", "));
        }
        out.push('\n');
        for (id, node) in self.metadata.iter().enumerate() {
            if let Some(def) = self.fmt_md_def(id, node) {
                let _ = writeln!(out, "{def}");
            }
        }

        Ok(out)
    }

    fn fmt_inst(
        &self,
        inst: &Inst,
        local_vals: &[ValueEntry],
        local_names: &HashMap<usize, String>,
        bb_labels: &HashMap<usize, String>,
    ) -> Option<String> {
        let lhs_prefix = inst
            .val_id
            .and_then(|vid| local_names.get(&vid))
            .map(|nm| format!("{nm} = "))
            .unwrap_or_default();
        let val = |vid: usize| self.fmt_val_ref(vid, local_vals, local_names);
        let bb_ref = |bb: usize| {
            bb_labels
                .get(&bb)
                .map(|s| format!("%{s}"))
                .unwrap_or_else(|| format!("%{bb}"))
        };

        let body = match &inst.kind {
            InstKind::BinOp {
                opcode,
                flags,
                lhs,
                rhs,
            } => {
                let op = binop_name(*opcode, inst.ty_id, &self.types);
                let mut fl = String::new();
                if is_fp_type(inst.ty_id, &self.types) {
                    fl = fmt_fast_math_flags(*flags);
                } else if (*opcode == 0 || *opcode == 1 || *opcode == 2 || *opcode == 5)
                    && (*flags & 1) != 0
                {
                    fl.push_str(" nuw");
                }
                if !is_fp_type(inst.ty_id, &self.types)
                    && (*opcode == 0 || *opcode == 1 || *opcode == 2 || *opcode == 5)
                    && (*flags & 2) != 0
                {
                    fl.push_str(" nsw");
                }
                format!(
                    "{lhs_prefix}{op}{fl} {} {}, {}",
                    self.fmt_type(inst.ty_id),
                    val(*lhs),
                    val(*rhs)
                )
            }
            InstKind::Cast {
                opcode,
                val: src,
                dest_ty,
            } => {
                let src_ty = get_val_ty(*src, &self.values, local_vals).unwrap_or(0);
                format!(
                    "{lhs_prefix}{} {} {} to {}",
                    cast_op_name(*opcode),
                    self.fmt_type(src_ty),
                    val(*src),
                    self.fmt_type(*dest_ty)
                )
            }
            InstKind::Gep {
                inbounds,
                explicit_elem_ty,
                ptr,
                indices,
            } => {
                let ib = if *inbounds { " inbounds" } else { "" };
                let ptr_ty = get_val_ty(*ptr, &self.values, local_vals).unwrap_or(0);
                let et = explicit_elem_ty.unwrap_or_else(|| match self.types.get(ptr_ty) {
                    Some(LlvmType::Pointer(e, _)) => *e,
                    _ => ptr_ty,
                });
                let mut args = vec![
                    self.fmt_type(et),
                    format!("{} {}", self.fmt_type(ptr_ty), val(*ptr)),
                ];
                for &idx in indices {
                    let it = get_val_ty(idx, &self.values, local_vals).unwrap_or(0);
                    args.push(format!("{} {}", self.fmt_type(it), val(idx)));
                }
                format!("{lhs_prefix}getelementptr{ib} {}", args.join(", "))
            }
            InstKind::Select { cond, t, f } => {
                let ct = get_val_ty(*cond, &self.values, local_vals).unwrap_or(0);
                let tt = self.fmt_type(inst.ty_id);
                format!(
                    "{lhs_prefix}select {} {}, {tt} {}, {tt} {}",
                    self.fmt_type(ct),
                    val(*cond),
                    val(*t),
                    val(*f)
                )
            }
            InstKind::ExtractElt { vec, idx } => {
                let vt = get_val_ty(*vec, &self.values, local_vals).unwrap_or(0);
                let it = get_val_ty(*idx, &self.values, local_vals).unwrap_or(0);
                format!(
                    "{lhs_prefix}extractelement {} {}, {} {}",
                    self.fmt_type(vt),
                    val(*vec),
                    self.fmt_type(it),
                    val(*idx)
                )
            }
            InstKind::InsertElt { vec, elt, idx } => {
                let vt = get_val_ty(*vec, &self.values, local_vals).unwrap_or(0);
                let et = get_val_ty(*elt, &self.values, local_vals).unwrap_or(0);
                let it = get_val_ty(*idx, &self.values, local_vals).unwrap_or(0);
                format!(
                    "{lhs_prefix}insertelement {} {}, {} {}, {} {}",
                    self.fmt_type(vt),
                    val(*vec),
                    self.fmt_type(et),
                    val(*elt),
                    self.fmt_type(it),
                    val(*idx)
                )
            }
            InstKind::ShuffleVec { v1, v2, mask } => {
                let vt = get_val_ty(*v1, &self.values, local_vals).unwrap_or(0);
                let mt = get_val_ty(*mask, &self.values, local_vals).unwrap_or(0);
                format!(
                    "{lhs_prefix}shufflevector {} {}, {} {}, {} {}",
                    self.fmt_type(vt),
                    val(*v1),
                    self.fmt_type(vt),
                    val(*v2),
                    self.fmt_type(mt),
                    val(*mask)
                )
            }
            InstKind::Cmp {
                pred,
                fmf,
                lhs,
                rhs,
                ..
            } => {
                let lt = get_val_ty(*lhs, &self.values, local_vals).unwrap_or(0);
                let is_fp = is_fp_type(lt, &self.types);
                let (kw, pname, fl) = if is_fp {
                    ("fcmp", fcmp_pred_name(*pred), fmt_fast_math_flags(*fmf))
                } else {
                    ("icmp", icmp_pred_name(*pred), String::new())
                };
                format!(
                    "{lhs_prefix}{kw}{fl} {pname} {} {}, {}",
                    self.fmt_type(lt),
                    val(*lhs),
                    val(*rhs)
                )
            }
            InstKind::Ret(None) => "ret void".into(),
            InstKind::Ret(Some(v)) => {
                let vt = get_val_ty(*v, &self.values, local_vals).unwrap_or(0);
                format!("ret {} {}", self.fmt_type(vt), val(*v))
            }
            InstKind::BrUncond(bb) => format!("br label {}", bb_ref(*bb)),
            InstKind::BrCond { cond, t, f } => {
                format!(
                    "br i1 {}, label {}, label {}",
                    val(*cond),
                    bb_ref(*t),
                    bb_ref(*f)
                )
            }
            InstKind::Switch {
                cond,
                default_bb,
                cases,
            } => {
                let ct = get_val_ty(*cond, &self.values, local_vals).unwrap_or(0);
                let tname = self.fmt_type(ct);
                let cs: Vec<String> = cases
                    .iter()
                    .map(|&(cv, bb)| format!("{tname} {}, label {}", val(cv), bb_ref(bb)))
                    .collect();
                format!(
                    "switch {tname} {}, label {} [ {} ]",
                    val(*cond),
                    bb_ref(*default_bb),
                    cs.join(" ")
                )
            }
            InstKind::Unreachable => "unreachable".into(),
            InstKind::Phi { ty_id, incoming } => {
                let parts: Vec<String> = incoming
                    .iter()
                    .map(|&(v, bb)| format!("[ {}, {} ]", val(v), bb_ref(bb)))
                    .collect();
                format!(
                    "{lhs_prefix}phi {} {}",
                    self.fmt_type(*ty_id),
                    parts.join(", ")
                )
            }
            InstKind::Alloca {
                elem_ty,
                size_val,
                align,
                inalloca,
            } => {
                let ia = if *inalloca { "inalloca " } else { "" };
                let al = if *align != 0 {
                    format!(", align {align}")
                } else {
                    String::new()
                };
                let _ = size_val;
                format!("{lhs_prefix}alloca {ia}{}{al}", self.fmt_type(*elem_ty))
            }
            InstKind::Load {
                ptr,
                elem_ty,
                align,
                is_volatile,
            } => {
                let ptr_ty = get_val_ty(*ptr, &self.values, local_vals).unwrap_or(0);
                let et = elem_ty.unwrap_or(inst.ty_id);
                let vol = if *is_volatile { "volatile " } else { "" };
                let al = if *align != 0 {
                    format!(", align {align}")
                } else {
                    String::new()
                };
                format!(
                    "{lhs_prefix}load {vol}{}, {} {}{al}",
                    self.fmt_type(et),
                    self.fmt_type(ptr_ty),
                    val(*ptr)
                )
            }
            InstKind::Store {
                ptr,
                val: v,
                align,
                is_volatile,
            } => {
                let ptr_ty = get_val_ty(*ptr, &self.values, local_vals).unwrap_or(0);
                let vt = get_val_ty(*v, &self.values, local_vals).unwrap_or(0);
                let vol = if *is_volatile { "volatile " } else { "" };
                let al = if *align != 0 {
                    format!(", align {align}")
                } else {
                    String::new()
                };
                format!(
                    "store {vol}{} {}, {} {}{al}",
                    self.fmt_type(vt),
                    val(*v),
                    self.fmt_type(ptr_ty),
                    val(*ptr)
                )
            }
            InstKind::ExtractVal { agg, indices } => {
                let at = get_val_ty(*agg, &self.values, local_vals).unwrap_or(0);
                let idxs: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
                format!(
                    "{lhs_prefix}extractvalue {} {}, {}",
                    self.fmt_type(at),
                    val(*agg),
                    idxs.join(", ")
                )
            }
            InstKind::InsertVal {
                agg,
                val: v,
                indices,
            } => {
                let at = get_val_ty(*agg, &self.values, local_vals).unwrap_or(0);
                let vt = get_val_ty(*v, &self.values, local_vals).unwrap_or(0);
                let idxs: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
                format!(
                    "{lhs_prefix}insertvalue {} {}, {} {}, {}",
                    self.fmt_type(at),
                    val(*agg),
                    self.fmt_type(vt),
                    val(*v),
                    idxs.join(", ")
                )
            }
            InstKind::Call {
                tail,
                must_tail,
                callee,
                args,
                ..
            } => {
                let tk = if *must_tail {
                    "musttail "
                } else if *tail {
                    "tail "
                } else {
                    ""
                };
                let mut arg_strs = Vec::with_capacity(args.len());
                for (a, pty) in args {
                    match a {
                        CallArg::Value(v) => {
                            arg_strs.push(format!("{} {}", self.fmt_type(*pty), val(*v)));
                        }
                        CallArg::Metadata(None) => arg_strs.push("metadata !{}".into()),
                        CallArg::Metadata(Some(id)) => {
                            arg_strs.push(format!("metadata {}", self.fmt_md_node(*id)));
                        }
                    }
                }
                format!(
                    "{lhs_prefix}{tk}call {} {}({})",
                    self.fmt_type(inst.ty_id),
                    val(*callee),
                    arg_strs.join(", ")
                )
            }
            InstKind::Fence {
                ordering,
                synch_scope,
            } => {
                let sc = if *synch_scope == 0 {
                    "singlethread "
                } else {
                    ""
                };
                format!("fence {sc}{}", ordering_name(*ordering))
            }
            InstKind::AtomicRmw {
                ptr,
                val: v,
                op,
                is_volatile,
                ordering,
                synch_scope,
            } => {
                let ptr_ty = get_val_ty(*ptr, &self.values, local_vals).unwrap_or(0);
                let vt = get_val_ty(*v, &self.values, local_vals).unwrap_or(0);
                let vol = if *is_volatile { "volatile " } else { "" };
                let sc = if *synch_scope == 0 {
                    "singlethread "
                } else {
                    ""
                };
                format!(
                    "{lhs_prefix}atomicrmw {vol}{} {} {}, {} {} {sc}{}",
                    atomicrmw_op_name(*op),
                    self.fmt_type(ptr_ty),
                    val(*ptr),
                    self.fmt_type(vt),
                    val(*v),
                    ordering_name(*ordering)
                )
            }
            InstKind::CmpXchg {
                ptr,
                cmp,
                new_val,
                is_volatile,
                succ_ord,
                fail_ord,
                synch_scope,
                is_weak,
            } => {
                let ptr_ty = get_val_ty(*ptr, &self.values, local_vals).unwrap_or(0);
                let vt = get_val_ty(*cmp, &self.values, local_vals).unwrap_or(0);
                let wk = if *is_weak { "weak " } else { "" };
                let vol = if *is_volatile { "volatile " } else { "" };
                let sc = if *synch_scope == 0 {
                    "singlethread "
                } else {
                    ""
                };
                format!(
                    "{lhs_prefix}cmpxchg {wk}{vol}{} {}, {} {}, {} {} {sc}{} {}",
                    self.fmt_type(ptr_ty),
                    val(*ptr),
                    self.fmt_type(vt),
                    val(*cmp),
                    self.fmt_type(vt),
                    val(*new_val),
                    ordering_name(*succ_ord),
                    ordering_name(*fail_ord)
                )
            }
            InstKind::Opaque(code) => format!("; unsupported LLVM opcode {code}"),
        };
        Some(body)
    }

    // -----------------------------------------------------------------------
    // Direct binary DXIL metadata helpers
    // -----------------------------------------------------------------------

    /// Returns `true` if the module contains real `half` or `i16` types.
    pub fn has_native16_types(&self) -> bool {
        self.types
            .iter()
            .any(|t| matches!(t, LlvmType::Half | LlvmType::Integer(16)))
    }

    fn named_md_first_tuple(&self, name: &str) -> Option<&[Option<usize>]> {
        let nmd = self.named_md.iter().find(|n| n.name == name)?;
        let &id = nmd.nodes.first()?;
        match self.metadata.get(id)? {
            MdNodeKind::Tuple { ops, .. } => Some(ops.as_slice()),
            _ => None,
        }
    }

    fn md_i64(&self, opt: Option<usize>) -> Option<i64> {
        let id = opt?;
        let MdNodeKind::Value { val_id, .. } = self.metadata.get(id)? else {
            return None;
        };
        match self.values.get(*val_id)?.kind {
            GlobalValKind::Constant(ConstantExpr::Int64(v)) => Some(v),
            GlobalValKind::Constant(ConstantExpr::Null) => Some(0),
            _ => None,
        }
    }

    fn md_str(&self, opt: Option<usize>) -> Option<&str> {
        let id = opt?;
        match self.metadata.get(id)? {
            MdNodeKind::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn md_tuple(&self, opt: Option<usize>) -> Option<&[Option<usize>]> {
        let id = opt?;
        match self.metadata.get(id)? {
            MdNodeKind::Tuple { ops, .. } => Some(ops.as_slice()),
            _ => None,
        }
    }

    /// Reads `(kind, major, minor)` directly from `!dx.shaderModel` in binary metadata.
    pub fn dxil_shader_model(&self) -> Result<(String, i64, i64), DxilError> {
        let ops = self
            .named_md_first_tuple("dx.shaderModel")
            .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel metadata not found".into()))?;
        if ops.len() < 3 {
            return Err(DxilError::InvalidIr("dx.shaderModel tuple incomplete".into()));
        }
        let kind = self
            .md_str(ops[0])
            .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel kind missing".into()))?
            .to_string();
        let maj = self
            .md_i64(ops[1])
            .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel major missing".into()))?;
        let min = self
            .md_i64(ops[2])
            .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel minor missing".into()))?;
        Ok((kind, maj, min))
    }

    /// Extracts mesh-shader tag 9 metadata directly from binary DXIL bitcode.
    #[allow(clippy::type_complexity)]
    pub fn extract_ms_state(
        &self,
    ) -> Result<(String, i64, i64, [i64; 3], i64, i64, i64, u32, i64), DxilError> {
        let (kind, maj, min) = self.dxil_shader_model()?;
        let ep = self
            .named_md_first_tuple("dx.entryPoints")
            .ok_or_else(|| DxilError::InvalidIr("dx.entryPoints metadata not found".into()))?;
        if ep.len() < 5 {
            return Err(DxilError::InvalidIr("dx.entryPoints tuple incomplete".into()));
        }
        let props = self
            .md_tuple(ep[4])
            .ok_or_else(|| DxilError::InvalidIr("no shader flags".into()))?;
        let mut flags = 0i64;
        let mut ms_state = None;
        let mut i = 0;
        while i + 1 < props.len() {
            match self.md_i64(props[i]) {
                Some(0) => {
                    if let Some(f) = self.md_i64(props[i + 1]) {
                        flags = f;
                    }
                }
                Some(9) => ms_state = self.md_tuple(props[i + 1]),
                _ => {}
            }
            i += 2;
        }
        let st = ms_state.ok_or_else(|| DxilError::InvalidIr("no mesh shader state".into()))?;
        if st.len() < 4 {
            return Err(DxilError::InvalidIr("mesh shader state incomplete".into()));
        }
        let nt = self
            .md_tuple(st[0])
            .ok_or_else(|| DxilError::InvalidIr("numthreads tuple invalid".into()))?;
        let ntx = self.md_i64(nt.first().copied().flatten()).unwrap_or(1);
        let nty = self.md_i64(nt.get(1).copied().flatten()).unwrap_or(1);
        let ntz = self.md_i64(nt.get(2).copied().flatten()).unwrap_or(1);
        let max_verts = self
            .md_i64(st[1])
            .ok_or_else(|| DxilError::InvalidIr("max_verts invalid".into()))?;
        let max_prims = self
            .md_i64(st[2])
            .ok_or_else(|| DxilError::InvalidIr("max_prims invalid".into()))?;
        let topo = self
            .md_i64(st[3])
            .ok_or_else(|| DxilError::InvalidIr("topology invalid".into()))?;
        let payload_bytes = if st.len() >= 5 {
            let pb = self.md_i64(st[4]).unwrap_or(0);
            if pb > 0 && pb <= AS_MAX_PAYLOAD_BYTES {
                pb as u32
            } else {
                0
            }
        } else {
            0
        };
        Ok((
            kind,
            maj,
            min,
            [ntx, nty, ntz],
            max_verts,
            max_prims,
            topo,
            payload_bytes,
            flags,
        ))
    }

    /// Extracts amplification-shader tag 10 metadata directly from binary DXIL bitcode.
    #[allow(clippy::type_complexity)]
    pub fn extract_as_state(&self) -> Result<(String, i64, i64, [i64; 3], u32, i64), DxilError> {
        let (kind, maj, min) = self.dxil_shader_model()?;
        let ep = self
            .named_md_first_tuple("dx.entryPoints")
            .ok_or_else(|| DxilError::InvalidIr("dx.entryPoints metadata not found".into()))?;
        if ep.len() < 5 {
            return Err(DxilError::InvalidIr("dx.entryPoints tuple incomplete".into()));
        }
        let props = self
            .md_tuple(ep[4])
            .ok_or_else(|| DxilError::InvalidIr("AS: no shader flags".into()))?;
        let mut flags = 0i64;
        let mut as_state = None;
        let mut i = 0;
        while i + 1 < props.len() {
            match self.md_i64(props[i]) {
                Some(0) => {
                    if let Some(f) = self.md_i64(props[i + 1]) {
                        flags = f;
                    }
                }
                Some(10) => as_state = self.md_tuple(props[i + 1]),
                _ => {}
            }
            i += 2;
        }
        let st = as_state
            .ok_or_else(|| DxilError::InvalidIr("AS: amplification shader state missing".into()))?;
        if st.len() < 2 {
            return Err(DxilError::InvalidIr(
                "AS: amplification shader state incomplete".into(),
            ));
        }
        let nt = self
            .md_tuple(st[0])
            .ok_or_else(|| DxilError::InvalidIr("AS: numthreads tuple invalid".into()))?;
        let ntx = self.md_i64(nt.first().copied().flatten()).unwrap_or(1);
        let nty = self.md_i64(nt.get(1).copied().flatten()).unwrap_or(1);
        let ntz = self.md_i64(nt.get(2).copied().flatten()).unwrap_or(1);
        let pb = self
            .md_i64(st[1])
            .ok_or_else(|| DxilError::InvalidIr("AS: payload_bytes invalid".into()))?;
        if !(0..=AS_MAX_PAYLOAD_BYTES).contains(&pb) {
            return Err(DxilError::PayloadOutOfRange {
                actual: pb,
                max: AS_MAX_PAYLOAD_BYTES as u32,
            });
        }
        Ok((kind, maj, min, [ntx, nty, ntz], pb as u32, flags))
    }
}

fn is_fp_type(ty_id: usize, types: &[LlvmType]) -> bool {
    match types.get(ty_id) {
        Some(LlvmType::Half)
        | Some(LlvmType::Float)
        | Some(LlvmType::Double)
        | Some(LlvmType::X86Fp80)
        | Some(LlvmType::Fp128)
        | Some(LlvmType::PpcFp128) => true,
        Some(LlvmType::Vector(_, et)) => is_fp_type(*et, types),
        _ => false,
    }
}

fn binop_name(opcode: u64, ty_id: usize, types: &[LlvmType]) -> &'static str {
    let fp = is_fp_type(ty_id, types);
    match opcode {
        0 => {
            if fp {
                "fadd"
            } else {
                "add"
            }
        }
        1 => {
            if fp {
                "fsub"
            } else {
                "sub"
            }
        }
        2 => {
            if fp {
                "fmul"
            } else {
                "mul"
            }
        }
        3 => "udiv",
        4 => {
            if fp {
                "fdiv"
            } else {
                "sdiv"
            }
        }
        5 => "urem",
        6 => {
            if fp {
                "frem"
            } else {
                "srem"
            }
        }
        7 => "shl",
        8 => "lshr",
        9 => "ashr",
        10 => "and",
        11 => "or",
        12 => "xor",
        _ => "add",
    }
}

fn cast_op_name(opcode: u64) -> &'static str {
    match opcode {
        0 => "trunc",
        1 => "zext",
        2 => "sext",
        3 => "fptoui",
        4 => "fptosi",
        5 => "uitofp",
        6 => "sitofp",
        7 => "fptrunc",
        8 => "fpext",
        9 => "ptrtoint",
        10 => "inttoptr",
        11 => "bitcast",
        12 => "addrspacecast",
        _ => "bitcast",
    }
}

fn icmp_pred_name(pred: u64) -> &'static str {
    match pred {
        32 => "eq",
        33 => "ne",
        34 => "ugt",
        35 => "uge",
        36 => "ult",
        37 => "ule",
        38 => "sgt",
        39 => "sge",
        40 => "slt",
        41 => "sle",
        _ => "eq",
    }
}

fn fcmp_pred_name(pred: u64) -> &'static str {
    match pred {
        0 => "false",
        1 => "oeq",
        2 => "ogt",
        3 => "oge",
        4 => "olt",
        5 => "ole",
        6 => "one",
        7 => "ord",
        8 => "uno",
        9 => "ueq",
        10 => "ugt",
        11 => "uge",
        12 => "ult",
        13 => "ule",
        14 => "une",
        15 => "true",
        _ => "oeq",
    }
}

fn fmt_fast_math_flags(flags: u64) -> String {
    let mut s = String::new();
    if (flags & (1 << 0)) != 0 {
        s.push_str(" fast");
        return s;
    }
    if (flags & (1 << 1)) != 0 {
        s.push_str(" nnan");
    }
    if (flags & (1 << 2)) != 0 {
        s.push_str(" ninf");
    }
    if (flags & (1 << 3)) != 0 {
        s.push_str(" nsz");
    }
    if (flags & (1 << 4)) != 0 {
        s.push_str(" arcp");
    }
    s
}

fn ordering_name(ord: u64) -> &'static str {
    match ord {
        1 => "unordered",
        2 => "monotonic",
        3 => "acquire",
        4 => "release",
        5 => "acq_rel",
        6 => "seq_cst",
        _ => "monotonic",
    }
}

fn atomicrmw_op_name(op: u64) -> &'static str {
    match op {
        0 => "xchg",
        1 => "add",
        2 => "sub",
        3 => "and",
        4 => "nand",
        5 => "or",
        6 => "xor",
        7 => "max",
        8 => "min",
        9 => "umax",
        10 => "umin",
        _ => "add",
    }
}

fn linkage_keyword(linkage: u64) -> &'static str {
    match linkage {
        0 => "", // external
        1 => "weak ",
        2 => "appending ",
        3 => "internal ",
        4 => "linkonce ",
        5 => "dllimport ",
        6 => "dllexport ",
        7 => "extern_weak ",
        8 => "common ",
        9 => "private ",
        10 => "weak_odr ",
        11 => "linkonce_odr ",
        _ => "",
    }
}

fn fmt_llvm_ident(sigil: char, name: &str) -> String {
    let safe = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$' || b == b'-')
        && !name.as_bytes()[0].is_ascii_digit();
    if safe {
        format!("{sigil}{name}")
    } else {
        format!("{sigil}\"{}\"", escape_llvm_str(name))
    }
}

fn escape_llvm_str(s: &str) -> String {
    escape_llvm_bytes(s.as_bytes())
}

fn escape_llvm_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x20..0x7F).contains(&b) && b != b'"' && b != b'\\' {
            out.push(b as char);
        } else {
            let _ = write!(out, "\\{b:02X}");
        }
    }
    out
}

fn fmt_f32_llvm(v: f32) -> String {
    let d = v as f64;
    if d.is_finite() {
        // Check if shortest representation round-trips as f32 exactly.
        let s = format!("{v:e}");
        if let Ok(parsed) = s.parse::<f64>() {
            if parsed as f32 == v && (parsed.to_bits() == d.to_bits()) {
                return format_exp_llvm(d);
            }
        }
    }
    format!("0x{:016X}", d.to_bits())
}

fn fmt_f64_llvm(d: f64) -> String {
    if d.is_finite() {
        format_exp_llvm(d)
    } else {
        format!("0x{:016X}", d.to_bits())
    }
}

fn format_exp_llvm(d: f64) -> String {
    let s = format!("{d:.6e}");
    if let Some((mant, exp)) = s.split_once('e') {
        let e: i32 = exp.parse().unwrap_or(0);
        if e >= 0 {
            format!("{mant}e+{e:02}")
        } else {
            format!("{mant}e-{:02}", e.unsigned_abs())
        }
    } else {
        s
    }
}

// ===========================================================================
// PART B — Structured LLVM 3.7 text IR helpers (port of llvm_ir.cpp)
// ===========================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigElem {
    pub id: i64,
    pub name: String,
    pub comp: i64,
    pub sem_idx: Vec<i64>,
    pub kind: i64,
    pub interp: i64,
    pub rows: i64,
    pub cols: i64,
    pub start_row: i64,
    pub start_col: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderKind {
    pub kind: String,
    pub major: i64,
    pub minor: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryInfo {
    pub eid: i64,
    pub eitems: Vec<String>,
    pub sig: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadField {
    pub gep_path: Vec<i32>,
    pub scalar_ty: String,
    pub array_len: i32,
    pub dword_offset: i32,
}

pub fn parse_int(item: &str) -> Result<i64, DxilError> {
    let t = item.trim();
    let tok = t
        .rsplit([' ', '\t'])
        .next()
        .unwrap_or(t);
    if tok.is_empty() {
        return Err(DxilError::InvalidIr("int_val: empty token".into()));
    }
    tok.parse::<i64>()
        .map_err(|_| DxilError::InvalidIr(format!("int_val: invalid token: {tok}")))
}

pub fn is_integer_literal(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let rest = t
        .strip_prefix('-')
        .or_else(|| t.strip_prefix('+'))
        .unwrap_or(t);
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

pub fn gcd(mut a: i64, mut b: i64) -> i64 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[derive(Clone, Debug)]
pub struct IrModule {
    pub lines: Vec<String>,
    pub md: BTreeMap<i64, String>,
    pub next_md: i64,
}

impl IrModule {
    pub fn parse(text: &str) -> Self {
        let lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
        let mut md = BTreeMap::new();
        for ln in &lines {
            if let Some((id, body)) = parse_md_def_line(ln) {
                md.insert(id, body.to_string());
            }
        }
        let next_md = md.keys().next_back().map(|&k| k + 1).unwrap_or(0);
        Self { lines, md, next_md }
    }

    pub fn named_md(&self, name: &str) -> Option<String> {
        let prefix = format!("!{name} = !{{");
        for ln in &self.lines {
            let l = ln.trim_end_matches('\r');
            if l.starts_with(&prefix) && l.ends_with('}') && l.len() > prefix.len() {
                return Some(l[prefix.len()..l.len() - 1].to_string());
            }
        }
        None
    }

    pub fn set_md(&mut self, i: i64, body: &str) -> Result<(), DxilError> {
        self.md.insert(i, body.to_string());
        let prefix = format!("!{i} = ");
        for ln in &mut self.lines {
            if ln.starts_with(&prefix) {
                *ln = format!("{prefix}{body}");
                return Ok(());
            }
        }
        Err(DxilError::InvalidIr(format!("metadata !{i} not found")))
    }

    pub fn add_md(&mut self, body: &str) -> i64 {
        let i = self.next_md;
        self.next_md += 1;
        self.md.insert(i, body.to_string());
        self.lines.push(format!("!{i} = {body}"));
        i
    }

    pub fn md_at(&self, i: i64) -> Result<&str, DxilError> {
        self.md
            .get(&i)
            .map(|s| s.as_str())
            .ok_or_else(|| DxilError::InvalidIr(format!("metadata !{i} not found")))
    }

    pub fn items_of(&self, item: &str) -> Result<Vec<String>, DxilError> {
        let r = md_ref(item)
            .ok_or_else(|| DxilError::InvalidIr(format!("metadata reference expected: {item}")))?;
        let items = md_items(self.md_at(r)?)?
            .ok_or_else(|| DxilError::InvalidIr("metadata tuple expected".into()))?;
        Ok(items)
    }

    pub fn list_of(&self, item: &str) -> Result<Vec<String>, DxilError> {
        if item != "null" {
            self.items_of(item)
        } else {
            Ok(Vec::new())
        }
    }

    pub fn to_text(&self) -> String {
        self.lines.join("\n")
    }
}

pub fn md_items(raw: &str) -> Result<Option<Vec<String>>, DxilError> {
    let body = raw.trim();
    if body == "null" {
        return Ok(None);
    }
    if !(body.starts_with("!{") && body.ends_with('}')) {
        let preview: String = body.chars().take(80).collect();
        return Err(DxilError::InvalidIr(format!(
            "invalid metadata tuple: {preview}"
        )));
    }
    let inner = &body[2..body.len() - 1];
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut cur = String::new();
    for ch in inner.chars() {
        if in_str {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_str = true;
                cur.push(ch);
            }
            '{' | '[' | '(' | '<' => {
                depth += 1;
                cur.push(ch);
            }
            '}' | ']' | ')' | '>' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => {
                items.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    Ok(Some(items))
}

pub fn md_ref(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let digits = t.strip_prefix('!')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i64>().ok()
}

pub fn parse_md_def_line(line: &str) -> Option<(i64, &str)> {
    let rest = line.strip_prefix('!')?;
    let dig_end = rest
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if dig_end == 0 {
        return None;
    }
    let after = &rest[dig_end..];
    let body = after.strip_prefix(" = ")?;
    let id = rest[..dig_end].parse::<i64>().ok()?;
    Some((id, body.trim_end_matches('\r')))
}

pub fn parse_sig_elements(m: &IrModule, list_ref: Option<i64>) -> Result<Vec<SigElem>, DxilError> {
    let mut elems = Vec::new();
    let Some(lr) = list_ref else {
        return Ok(elems);
    };
    let Some(list_items) = md_items(m.md_at(lr)?)? else {
        return Ok(elems);
    };
    for r in list_items {
        let Some(rr) = md_ref(&r) else { continue };
        let Some(it) = md_items(m.md_at(rr)?)? else {
            continue;
        };
        if it.len() < 10 {
            return Err(DxilError::InvalidIr(
                "incomplete signature element metadata".into(),
            ));
        }
        let name = it[1]
            .strip_prefix("!\"")
            .and_then(|s| s.strip_suffix('"'))
            .ok_or_else(|| DxilError::InvalidIr(format!("invalid signature name: {}", it[1])))?
            .to_string();
        let mut sem_idx = Vec::new();
        if let Some(sr) = md_ref(&it[4]) {
            if let Some(sem_items) = md_items(m.md_at(sr)?)? {
                for x in sem_items {
                    sem_idx.push(parse_int(&x)?);
                }
            }
        }
        elems.push(SigElem {
            id: parse_int(&it[0])?,
            name,
            comp: parse_int(&it[2])?,
            sem_idx,
            kind: parse_int(&it[3])?,
            interp: parse_int(&it[5])?,
            rows: parse_int(&it[6])?,
            cols: parse_int(&it[7])?,
            start_row: parse_int(&it[8])?,
            start_col: parse_int(&it[9])?,
        });
    }
    Ok(elems)
}

pub fn parse_ps_inputs(ps_ll_raw: &str) -> Result<Vec<SigElem>, DxilError> {
    let clean = strip_debug_info(ps_ll_raw);
    let m = IrModule::parse(&clean);
    let ei = entry_info_of(&m)?;
    parse_sig_elements(&m, md_ref(&ei.sig[0]))
}

pub fn entry_info_of(m: &IrModule) -> Result<EntryInfo, DxilError> {
    let ep_opt = m
        .named_md("dx.entryPoints")
        .ok_or_else(|| DxilError::InvalidIr("dx.entryPoints metadata not found".into()))?;
    let ep = md_items(&format!("!{{{ep_opt}}}"))?
        .filter(|v| !v.is_empty())
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.entryPoints".into()))?;
    let eid = md_ref(&ep[0])
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.entryPoints reference".into()))?;
    let items = md_items(m.md_at(eid)?)?
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.entryPoints tuple".into()))?;
    if items.len() < 5 {
        return Err(DxilError::InvalidIr("incomplete dx.entryPoints entry".into()));
    }
    let mut sig = match md_ref(&items[2]) {
        Some(sr) => md_items(m.md_at(sr)?)?.unwrap_or_else(|| vec!["null".into(); 3]),
        None => vec!["null".into(); 3],
    };
    while sig.len() < 3 {
        sig.push("null".into());
    }
    Ok(EntryInfo {
        eid,
        eitems: items,
        sig,
    })
}

pub fn shader_kind_of(m: &IrModule) -> Result<ShaderKind, DxilError> {
    let sm_name = m
        .named_md("dx.shaderModel")
        .ok_or_else(|| DxilError::InvalidIr("dx.shaderModel metadata not found".into()))?;
    let sm_ref = md_ref(&sm_name)
        .ok_or_else(|| DxilError::InvalidIr("invalid dx.shaderModel reference".into()))?;
    let body = m.md_at(sm_ref)?;
    let items = md_items(body)?
        .ok_or_else(|| DxilError::InvalidIr(format!("invalid dx.shaderModel: {body}")))?;
    if items.len() < 3 {
        return Err(DxilError::InvalidIr(format!("invalid dx.shaderModel: {body}")));
    }
    let kind = items[0]
        .strip_prefix("!\"")
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| DxilError::InvalidIr(format!("invalid dx.shaderModel: {body}")))?
        .to_string();
    let major = parse_int(&items[1])?;
    let minor = parse_int(&items[2])?;
    Ok(ShaderKind { kind, major, minor })
}

pub fn entry_fn_name(eitem0: &str) -> Result<String, DxilError> {
    let at = eitem0
        .find('@')
        .ok_or_else(|| DxilError::InvalidIr("invalid entry function name".into()))?;
    let rest = &eitem0[at + 1..];
    let end = rest
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$'))
        .unwrap_or(rest.len());
    if end == 0 {
        return Err(DxilError::InvalidIr("empty entry function name".into()));
    }
    Ok(rest[..end].to_string())
}

pub fn attr_group(m: &mut IrModule, want: &str) -> i64 {
    let mut max_n = -1i64;
    for ln in &m.lines {
        let Some(rest) = ln.strip_prefix("attributes #") else {
            continue;
        };
        let dig_end = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        if dig_end == 0 {
            continue;
        }
        let Ok(n) = rest[..dig_end].parse::<i64>() else {
            continue;
        };
        max_n = max_n.max(n);
        if let Some(after) = rest[dig_end..].strip_prefix(" = { ") {
            if let Some(body) = after.strip_suffix(" }") {
                if body == want {
                    return n;
                }
            }
        }
    }
    let n = max_n + 1;
    m.lines.push(format!("attributes #{n} = {{ {want} }}"));
    n
}

pub fn ensure_type(m: &mut IrModule, name: &str, body: &str) {
    let prefix = format!("{name} = type");
    if m.lines.iter().any(|ln| ln.starts_with(&prefix)) {
        return;
    }
    let mut best = None;
    for (k, ln) in m.lines.iter().enumerate() {
        if ln.starts_with('%') && ln.contains(" = type") {
            best = Some(k);
        }
    }
    let ins = match best {
        Some(k) => k + 1,
        None => m.lines.len().min(3),
    };
    m.lines.insert(ins, format!("{name} = type {body}"));
}

pub fn call_name_at(s: &str) -> Option<&str> {
    let p = s.find('@')?;
    let rest = &s[p + 1..];
    let end = rest
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$'))?;
    if end == 0 || rest.as_bytes().get(end) != Some(&b'(') {
        return None;
    }
    Some(&rest[..end])
}

pub fn drop_unused_decls(lines: Vec<String>) -> Vec<String> {
    let mut used = HashSet::new();
    for ln in &lines {
        if ln.starts_with("declare") {
            continue;
        }
        let mut pos = 0;
        while let Some(rel) = ln[pos..].find('@') {
            let abs = pos + rel;
            if let Some(nm) = call_name_at(&ln[abs..]) {
                used.insert(nm.to_string());
            }
            pos = abs + 1;
        }
    }
    lines
        .into_iter()
        .filter(|ln| {
            if !ln.starts_with("declare") {
                return true;
            }
            match call_name_at(ln) {
                Some(nm) => used.contains(nm),
                None => true,
            }
        })
        .collect()
}

pub fn ensure_decl(m: &mut IrModule, name: &str, decl: &str) {
    let call = format!("@{name}(");
    if m.lines
        .iter()
        .any(|ln| ln.starts_with("declare") && ln.contains(&call))
    {
        return;
    }
    m.lines.push(decl.to_string());
}

pub struct GroupOffsetResult {
    pub lines: String,
    pub cbv_id: i64,
}

pub fn add_group_offset(
    m: &mut IrModule,
    res: &mut [String],
    legacy_handles: bool,
) -> Result<GroupOffsetResult, DxilError> {
    ensure_type(m, "%dx.types.Handle", "{ i8* }");
    ensure_type(m, "%dx.types.CBufRet.i32", "{ i32, i32, i32, i32 }");
    // 16-byte CBV (`[ox,oy,oz,nx]`): dword 3 carries `nx` (>= 1 on direct
    // DispatchMesh, 0 on ExecuteIndirect where the engine binds zeros) so the
    // FAST VS can select magic vs udiv division from the CBV instead of
    // reading past the 12-byte indirect argument record. DXC validates
    // `extractvalue ..., 3` only when the declared CBV size covers 16 B; the
    // engine upload slot already provides 6 dwords (256 B slot).
    ensure_type(m, "%struct.EmuGroupOffset", "{ <4 x i32> }");
    let mut lst = m.list_of(&res[2])?;
    let cbv_id = lst.len() as i64;
    let nid = m.add_md(&format!(
        "!{{i32 {cbv_id}, %struct.EmuGroupOffset* undef, !\"\", i32 {EMU_SPACE}, i32 0, i32 1, i32 16, null}}"
    ));
    lst.push(format!("!{nid}"));
    res[2] = format!("!{}", m.add_md(&format!("!{{{}}}", lst.join(", "))));
    let ro = attr_group(m, "nounwind readonly");
    ensure_decl(
        m,
        "dx.op.cbufferLoadLegacy.i32",
        &format!(
            "declare %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32, %dx.types.Handle, i32) #{ro}"
        ),
    );
    let mut out = String::new();
    if legacy_handles {
        ensure_decl(
            m,
            "dx.op.createHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1) #{ro}"
            ),
        );
        let _ = writeln!(
            out,
            "  %emu.cb = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 2, i32 {cbv_id}, i32 0, i1 false)"
        );
    } else {
        let _ = writeln!(
            out,
            "  %emu.hc = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 0, i32 0, i32 {EMU_SPACE}, i8 2 }}, i32 0, i1 false)"
        );
        let _ = writeln!(
            out,
            "  %emu.cb = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.hc, %dx.types.ResourceProperties {{ i32 13, i32 16 }})"
        );
    }
    let _ = writeln!(
        out,
        "  %emu.o = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 0)"
    );
    let _ = writeln!(out, "  %emu.ox = extractvalue %dx.types.CBufRet.i32 %emu.o, 0");
    let _ = writeln!(out, "  %emu.oy = extractvalue %dx.types.CBufRet.i32 %emu.o, 1");
    out.push_str("  %emu.oz = extractvalue %dx.types.CBufRet.i32 %emu.o, 2");
    Ok(GroupOffsetResult { lines: out, cbv_id })
}

/// Result of [`add_group_bounds`]: emission lines plus the appended CBV id.
pub struct GroupBoundsResult {
    pub lines: String,
    pub cbv_id: i64,
}

/// Registers a 24-byte CBV at `space999, b0` holding root constants
/// `{ox, oy, oz, nx, ny, nz}` (`<6 x i32>`) and emits handle creation plus
/// two `cbufferLoadLegacy.i32` loads:
/// - index 0 -> `%emu.ox`, `%emu.oy`, `%emu.oz`, `%emu.dimx` (`nx`)
/// - index 1 -> `%emu.dimy` (`ny`), `%emu.dimz` (`nz`)
///
/// Used by the Tier-0 direct pull-VS converter. Its own 24-byte
/// `%struct.EmuGroupBounds` / `<6 x i32>` layout is independent from
/// [`add_group_offset`] (which now declares a 16-byte `<4 x i32>` CBV).
pub fn add_group_bounds(
    m: &mut IrModule,
    res: &mut [String],
    legacy_handles: bool,
) -> Result<GroupBoundsResult, DxilError> {
    ensure_type(m, "%dx.types.Handle", "{ i8* }");
    ensure_type(m, "%dx.types.CBufRet.i32", "{ i32, i32, i32, i32 }");
    ensure_type(m, "%dx.types.ResBind", "{ i32, i32, i32, i8 }");
    ensure_type(m, "%dx.types.ResourceProperties", "{ i32, i32 }");
    ensure_type(m, "%struct.EmuGroupBounds", "{ <6 x i32> }");
    let mut lst = m.list_of(&res[2])?;
    let cbv_id = lst.len() as i64;
    let nid = m.add_md(&format!(
        "!{{i32 {cbv_id}, %struct.EmuGroupBounds* undef, !\"\", i32 {EMU_SPACE}, i32 0, i32 1, i32 24, null}}"
    ));
    lst.push(format!("!{nid}"));
    res[2] = format!("!{}", m.add_md(&format!("!{{{}}}", lst.join(", "))));
    let ro = attr_group(m, "nounwind readonly");
    ensure_decl(
        m,
        "dx.op.cbufferLoadLegacy.i32",
        &format!(
            "declare %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32, %dx.types.Handle, i32) #{ro}"
        ),
    );
    let mut out = String::new();
    if legacy_handles {
        ensure_decl(
            m,
            "dx.op.createHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1) #{ro}"
            ),
        );
        let _ = writeln!(
            out,
            "  %emu.cb = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 2, i32 {cbv_id}, i32 0, i1 false)"
        );
    } else {
        ensure_decl(
            m,
            "dx.op.createHandleFromBinding",
            &format!(
                "declare %dx.types.Handle @dx.op.createHandleFromBinding(i32, %dx.types.ResBind, i32, i1) #{ro}"
            ),
        );
        ensure_decl(
            m,
            "dx.op.annotateHandle",
            &format!(
                "declare %dx.types.Handle @dx.op.annotateHandle(i32, %dx.types.Handle, %dx.types.ResourceProperties) #{ro}"
            ),
        );
        let _ = writeln!(
            out,
            "  %emu.hb = call %dx.types.Handle @dx.op.createHandleFromBinding(i32 217, %dx.types.ResBind {{ i32 0, i32 0, i32 {EMU_SPACE}, i8 2 }}, i32 0, i1 false)"
        );
        let _ = writeln!(
            out,
            "  %emu.cb = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %emu.hb, %dx.types.ResourceProperties {{ i32 13, i32 24 }})"
        );
    }
    let _ = writeln!(
        out,
        "  %emu.gb0 = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 0)"
    );
    let _ = writeln!(out, "  %emu.ox = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 0");
    let _ = writeln!(out, "  %emu.oy = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 1");
    let _ = writeln!(out, "  %emu.oz = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 2");
    let _ = writeln!(out, "  %emu.dimx = extractvalue %dx.types.CBufRet.i32 %emu.gb0, 3");
    let _ = writeln!(
        out,
        "  %emu.gb1 = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %emu.cb, i32 1)"
    );
    let _ = writeln!(out, "  %emu.dimy = extractvalue %dx.types.CBufRet.i32 %emu.gb1, 0");
    out.push_str("  %emu.dimz = extractvalue %dx.types.CBufRet.i32 %emu.gb1, 1");
    Ok(GroupBoundsResult { lines: out, cbv_id })
}

pub fn label_of(ln: &str) -> Option<String> {
    if let Some(rest) = ln.strip_prefix("; <label>:") {
        let end = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        if end > 0 {
            return Some(format!("%{}", &rest[..end]));
        }
    }
    if !ln.is_empty() && !ln.starts_with(' ') && !ln.starts_with('\t') && !ln.starts_with(';') {
        if let Some(colon) = ln.find(':') {
            let cand = &ln[..colon];
            if !cand.is_empty()
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$')
            {
                return Some(format!("%{cand}"));
            }
        }
    }
    None
}

fn extract_branch_labels(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = "label %";
    let mut pos = 0;
    while let Some(rel) = s[pos..].find(needle) {
        let start = pos + rel + needle.len();
        let rest = &s[start..];
        let end = rest
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$'))
            .unwrap_or(rest.len());
        if end > 0 {
            out.push(format!("%{}", &rest[..end]));
        }
        pos = start + end;
    }
    out
}

pub fn call_post_dominates(body: &[String], needle: &str) -> bool {
    let mut cur = "%0".to_string();
    let mut succ: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rets: HashSet<String> = HashSet::new();
    succ.insert(cur.clone(), Vec::new());
    let mut call_block: Option<String> = None;
    let mut calls = 0usize;

    for ln in body {
        if let Some(lbl) = label_of(ln) {
            cur = lbl;
            succ.entry(cur.clone()).or_default();
            continue;
        }
        if ln.contains(needle) {
            calls += 1;
            call_block = Some(cur.clone());
        }
        let s = ln.trim();
        if s.starts_with("br ") || s.starts_with("switch ") || s.starts_with("indirectbr ") {
            succ.insert(cur.clone(), extract_branch_labels(s));
        } else if s.starts_with("ret") || s.starts_with("unreachable") {
            rets.insert(cur.clone());
        }
    }

    let Some(cb) = call_block else {
        return false;
    };
    if calls != 1 {
        return false;
    }
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert("%0".into());
    let mut todo = vec!["%0".to_string()];
    while let Some(b) = todo.pop() {
        if b == cb {
            continue;
        }
        if rets.contains(&b) {
            return false;
        }
        if let Some(nexts) = succ.get(&b) {
            for n in nexts {
                if seen.insert(n.clone()) {
                    todo.push(n.clone());
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Vertex layout planning
// ---------------------------------------------------------------------------

pub fn kept_outputs<'a>(
    outputs: &'a [SigElem],
    ps_inputs: Option<&[SigElem]>,
) -> Vec<&'a SigElem> {
    let mut wanted: BTreeSet<(String, i64)> = BTreeSet::new();
    if let Some(psi) = ps_inputs {
        for e in psi {
            if is_system_generated_ps_input(&e.name) {
                continue;
            }
            let si = e.sem_idx.first().copied().unwrap_or(0);
            wanted.insert((e.name.to_ascii_uppercase(), si));
        }
    }
    let mut kept = Vec::new();
    for e in outputs {
        let n = e.name.to_ascii_uppercase();
        let si = e.sem_idx.first().copied().unwrap_or(0);
        if n == "SV_POSITION"
            || n == "SV_CULLDISTANCE"
            || n == "SV_CLIPDISTANCE"
            || wanted.contains(&(n, si))
        {
            kept.push(e);
        }
    }
    kept
}

pub fn row_bytes(e: &SigElem) -> i64 {
    if e.cols == 3 && e.rows > 1 {
        16
    } else {
        4 * e.cols
    }
}

pub fn plan_layout(
    outputs: &[SigElem],
    ps_inputs: Option<&[SigElem]>,
) -> (BTreeMap<i64, i64>, i64) {
    let kept = kept_outputs(outputs, ps_inputs);
    let mut by_size: BTreeMap<i64, Vec<&SigElem>> = BTreeMap::new();
    for e in kept {
        by_size.entry(row_bytes(e)).or_default().push(e);
    }
    let mut order: Vec<Option<&SigElem>> = Vec::new();
    if let Some(v) = by_size.get(&16) {
        for &e in v {
            order.push(Some(e));
        }
    }
    let mut b4: std::collections::VecDeque<&SigElem> = by_size
        .get(&4)
        .map(|v| v.iter().copied().collect())
        .unwrap_or_default();
    if let Some(v) = by_size.get(&12) {
        for &e in v {
            order.push(Some(e));
            order.push(b4.pop_front());
        }
    }
    if let Some(v) = by_size.get(&8) {
        for &e in v {
            order.push(Some(e));
        }
    }
    while let Some(e) = b4.pop_front() {
        order.push(Some(e));
    }

    let mut layout = BTreeMap::new();
    let mut off = 0i64;
    for item in order {
        match item {
            None => off += 4,
            Some(e) => {
                layout.insert(e.id, off);
                off += e.rows * row_bytes(e);
            }
        }
    }
    let s8 = (off + 7) & !7;
    let s16 = (off + 15) & !15;
    let stride = if s16 - off <= 4 { s16 } else { s8 }.max(4);
    (layout, stride)
}

/// Tier-1 packed-attribute predicate (Hito 5B).
///
/// An output signature element is safely compressible to `f16` in the packed
/// vertex scratch layout iff it is:
/// - not a system semantic (name does not start with `SV_`, case-insensitive),
/// - a 32-bit float (`comp == 9`; no integers, no `min16*`),
/// - interpolated (`interp != 1`, excluding `nointerpolation`),
/// - a single row (`rows == 1`).
///
/// `SV_Position` is always excluded and therefore stays bit-exact `float32`.
pub fn is_compressible_attr(e: &SigElem) -> bool {
    !e.name.to_ascii_uppercase().starts_with("SV_")
        && e.comp == 9
        && e.interp != 1
        && e.rows == 1
}

/// Deterministic element order matching [`plan_layout`]'s category sequencing
/// (16-byte first, then 12-byte interleaved with 4-byte, then 8-byte, then the
/// remaining 4-byte entries), skipping `plan_layout`'s padding placeholders.
fn packed_layout_order<'a>(
    outputs: &'a [SigElem],
    ps_inputs: Option<&[SigElem]>,
) -> Vec<&'a SigElem> {
    let kept = kept_outputs(outputs, ps_inputs);
    let mut by_size: BTreeMap<i64, Vec<&SigElem>> = BTreeMap::new();
    for e in kept {
        by_size.entry(row_bytes(e)).or_default().push(e);
    }
    let mut order: Vec<&SigElem> = Vec::new();
    if let Some(v) = by_size.get(&16) {
        order.extend(v.iter().copied());
    }
    let mut b4: std::collections::VecDeque<&SigElem> = by_size
        .get(&4)
        .map(|v| v.iter().copied().collect())
        .unwrap_or_default();
    if let Some(v) = by_size.get(&12) {
        for &e in v {
            order.push(e);
            if let Some(x) = b4.pop_front() {
                order.push(x);
            }
        }
    }
    if let Some(v) = by_size.get(&8) {
        order.extend(v.iter().copied());
    }
    while let Some(e) = b4.pop_front() {
        order.push(e);
    }
    // Guarantee `SV_Position` is element 0 (offset 0) for deterministic reads.
    if let Some(pos) = order
        .iter()
        .position(|e| e.name.eq_ignore_ascii_case("SV_POSITION"))
    {
        let e = order.remove(pos);
        order.insert(0, e);
    }
    order
}

/// Tier-1 packed vertex layout (`pso` FALLBACK with `PACKED_ATTR`).
///
/// - Compressible elements ([`is_compressible_attr`]): 2-byte aligned offset,
///   size `cols * 2` bytes (single row of `f16` components).
/// - Non-compressible elements: 4-byte aligned offset, size
///   `rows * row_bytes(e)` (4 bytes per component, `float32` exact for
///   `SV_Position`).
/// - Final `vertex_bytes` is rounded up to a multiple of 4.
pub fn plan_layout_packed(
    outputs: &[SigElem],
    ps_inputs: Option<&[SigElem]>,
) -> (BTreeMap<i64, i64>, i64) {
    let order = packed_layout_order(outputs, ps_inputs);
    let mut layout = BTreeMap::new();
    let mut off = 0i64;
    for e in order {
        if is_compressible_attr(e) {
            off = (off + 1) & !1;
            layout.insert(e.id, off);
            off += e.cols * 2;
        } else {
            off = (off + 3) & !3;
            layout.insert(e.id, off);
            off += e.rows * row_bytes(e);
        }
    }
    let stride = ((off + 3) & !3).max(4);
    (layout, stride)
}

pub fn alignment(off: i64, stride: i64) -> i64 {
    let mut a = 16;
    while a > 4 && (off % a != 0 || stride % a != 0) {
        a /= 2;
    }
    a
}

pub fn comp_type_name(comp: i64) -> Result<&'static str, DxilError> {
    Ok(match comp {
        1 => "bool",
        2 => "min16int",
        3 => "min16uint",
        4 => "int",
        5 => "uint",
        8 => "min16float",
        9 => "float",
        _ => {
            return Err(DxilError::Unsupported(format!(
                "unsupported component type {comp}"
            )))
        }
    })
}

pub fn hlsl_type(comp: i64, cols: i64) -> Result<String, DxilError> {
    let base = comp_type_name(comp)?;
    if cols == 1 {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}{cols}"))
    }
}

pub fn interp_name(interp: i64) -> &'static str {
    match interp {
        1 => "nointerpolation",
        3 => "centroid",
        4 => "noperspective",
        5 => "noperspective centroid",
        6 => "sample",
        7 => "noperspective sample",
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// NaN / Inf sanitization helpers
// ---------------------------------------------------------------------------

pub fn emit_non_finite_check(
    out: &mut Vec<String>,
    tmp_prefix: &str,
    counter: &mut i32,
    val: &str,
) -> String {
    let mut next = || {
        *counter += 1;
        format!("%emu.{tmp_prefix}{counter}")
    };
    let b = next();
    out.push(format!("  {b} = bitcast float {val} to i32"));
    let a = next();
    out.push(format!("  {a} = and i32 {b}, 2139095040"));
    let c = next();
    out.push(format!("  {c} = icmp eq i32 {a}, 2139095040"));
    c
}

pub fn emit_sanitize_single(
    out: &mut Vec<String>,
    tmp_prefix: &str,
    counter: &mut i32,
    val: &str,
) -> String {
    let cond = emit_non_finite_check(out, tmp_prefix, counter, val);
    *counter += 1;
    let s = format!("%emu.{tmp_prefix}{counter}");
    out.push(format!(
        "  {s} = select i1 {cond}, float 0.000000e+00, float {val}"
    ));
    s
}

// ---------------------------------------------------------------------------
// Debug info stripping & native 16-bit lowering
// ---------------------------------------------------------------------------

fn collect_metadata_refs(text: &str, out: &mut BTreeSet<i64>) {
    let bytes = text.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            in_str = !in_str;
            i += 1;
            continue;
        }
        if in_str {
            i += 1;
            continue;
        }
        if c == b'!' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut v = 0i64;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                v = v.saturating_mul(10).saturating_add((bytes[j] - b'0') as i64);
                j += 1;
            }
            out.insert(v);
            i = j;
            continue;
        }
        i += 1;
    }
}

fn is_debug_md_body(body: &str) -> bool {
    if body.contains("!GenericDebugNode(") {
        return true;
    }
    let bytes = body.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'!'
            && bytes[i + 1] == b'D'
            && bytes[i + 2] == b'I'
            && bytes[i + 3].is_ascii_alphabetic()
        {
            return true;
        }
        i += 1;
    }
    false
}

fn strip_dbg_suffix(line: &str) -> String {
    let mut s = line.to_string();
    while let Some(pos) = s.find("!dbg") {
        // Find trailing `!<digits>` after `!dbg` + whitespace.
        let after = &s[pos + 4..];
        let ws = after
            .bytes()
            .position(|b| b != b' ' && b != b'\t')
            .unwrap_or(after.len());
        let after_ws = &after[ws..];
        if let Some(digits_part) = after_ws.strip_prefix('!') {
            let dlen = digits_part
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(digits_part.len());
            if dlen > 0 {
                let end = pos + 4 + ws + 1 + dlen;
                let mut start = pos;
                while start > 0 && (s.as_bytes()[start - 1] == b' ' || s.as_bytes()[start - 1] == b'\t') {
                    start -= 1;
                }
                if start > 0 && s.as_bytes()[start - 1] == b',' {
                    start -= 1;
                }
                s.replace_range(start..end, "");
                continue;
            }
        }
        break;
    }
    s
}

fn extract_dbg_refs(line: &str, out: &mut BTreeSet<i64>) {
    let mut pos = 0;
    while let Some(rel) = line[pos..].find("!dbg") {
        let p = pos + rel + 4;
        let rest = &line[p..];
        let ws = rest
            .bytes()
            .position(|b| b != b' ' && b != b'\t')
            .unwrap_or(rest.len());
        if let Some(digs) = rest[ws..].strip_prefix('!') {
            let dlen = digs
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(digs.len());
            if dlen > 0 {
                if let Ok(id) = digs[..dlen].parse::<i64>() {
                    out.insert(id);
                }
            }
        }
        pos = p;
    }
}

/// Strips `@llvm.dbg.*`, `!dbg !N`, `!llvm.dbg.*`, and unreachable debug metadata closure.
pub fn strip_debug_info(ll: &str) -> String {
    let lines: Vec<&str> = ll.split('\n').collect();
    let mut defs: BTreeMap<i64, &str> = BTreeMap::new();
    for &ln in &lines {
        if let Some((id, body)) = parse_md_def_line(ln) {
            defs.insert(id, body);
        }
    }
    let mut debug_ids = BTreeSet::new();
    let mut work = Vec::new();
    for &ln in &lines {
        if ln.is_empty() {
            continue;
        }
        if ln.starts_with('!') {
            if let Some((id, body)) = parse_md_def_line(ln) {
                if is_debug_md_body(body) && debug_ids.insert(id) {
                    work.push(id);
                }
            } else if ln.starts_with("!llvm.dbg.") {
                let mut refs = BTreeSet::new();
                collect_metadata_refs(ln, &mut refs);
                for r in refs {
                    if debug_ids.insert(r) {
                        work.push(r);
                    }
                }
            }
            continue;
        }
        if ln.trim_start().starts_with(';') {
            continue;
        }
        if ln.contains("@llvm.dbg.") {
            let mut refs = BTreeSet::new();
            collect_metadata_refs(ln, &mut refs);
            for r in refs {
                if debug_ids.insert(r) {
                    work.push(r);
                }
            }
            continue;
        }
        let mut refs = BTreeSet::new();
        extract_dbg_refs(ln, &mut refs);
        for r in refs {
            if debug_ids.insert(r) {
                work.push(r);
            }
        }
    }
    while let Some(id) = work.pop() {
        if let Some(&body) = defs.get(&id) {
            let mut refs = BTreeSet::new();
            collect_metadata_refs(body, &mut refs);
            for r in refs {
                if debug_ids.insert(r) {
                    work.push(r);
                }
            }
        }
    }

    let mut protected = BTreeSet::new();
    let mut keep_work = Vec::new();
    let mut add_keep = |s: &str| {
        let mut refs = BTreeSet::new();
        collect_metadata_refs(s, &mut refs);
        for r in refs {
            if protected.insert(r) {
                keep_work.push(r);
            }
        }
    };
    for &ln in &lines {
        if ln.is_empty() {
            continue;
        }
        if ln.starts_with('!') {
            if ln.starts_with("!llvm.dbg.") {
                continue;
            }
            if let Some((id, _)) = parse_md_def_line(ln) {
                if !debug_ids.contains(&id) {
                    add_keep(ln);
                }
            } else {
                add_keep(ln);
            }
            continue;
        }
        if ln.trim_start().starts_with(';') || ln.contains("@llvm.dbg.") {
            continue;
        }
        let cleaned = strip_dbg_suffix(ln);
        add_keep(&cleaned);
    }
    while let Some(id) = keep_work.pop() {
        if let Some(&body) = defs.get(&id) {
            let mut refs = BTreeSet::new();
            collect_metadata_refs(body, &mut refs);
            for r in refs {
                if protected.insert(r) {
                    keep_work.push(r);
                }
            }
        }
    }

    let mut out = Vec::with_capacity(lines.len());
    for &ln in &lines {
        if ln.starts_with('!') {
            if ln.starts_with("!llvm.dbg.") {
                continue;
            }
            if let Some((id, _)) = parse_md_def_line(ln) {
                if debug_ids.contains(&id) && !protected.contains(&id) {
                    continue;
                }
            }
            out.push(ln.to_string());
            continue;
        }
        if !ln.trim_start().starts_with(';') && ln.contains("@llvm.dbg.") {
            continue;
        }
        out.push(strip_dbg_suffix(ln));
    }
    out.join("\n")
}

/// Token-aware check for real LLVM `half` / `i16` types on a single line.
pub fn line_has_real_native16_type(line: &str) -> bool {
    let is_prev = |c: u8| {
        c.is_ascii_alphanumeric()
            || matches!(c, b'_' | b'.' | b'%' | b'@' | b'!' | b'$' | b'#' | b'-')
    };
    let is_next = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'.';
    let has_tok = |s: &str, tok: &str| {
        let sb = s.as_bytes();
        let mut p = 0;
        while let Some(rel) = s[p..].find(tok) {
            let idx = p + rel;
            let prev_ok = idx == 0 || !is_prev(sb[idx - 1]);
            let end = idx + tok.len();
            let next_ok = end >= sb.len() || !is_next(sb[end]);
            if prev_ok && next_ok {
                return true;
            }
            p = end;
        }
        false
    };
    let t = line.trim();
    if t.is_empty()
        || t.starts_with(';')
        || t.starts_with('!')
        || t.starts_with("target datalayout")
        || line.contains("@llvm.dbg.")
    {
        return false;
    }
    let mut cleaned = String::with_capacity(line.len());
    let mut in_str = false;
    for ch in line.chars() {
        if ch == '"' {
            in_str = !in_str;
            cleaned.push(' ');
            continue;
        }
        if !in_str && ch == ';' {
            break;
        }
        if in_str {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    has_tok(&cleaned, "half") || has_tok(&cleaned, "i16")
}

pub fn has_native16_types(ll: &str) -> bool {
    ll.split('\n').any(line_has_real_native16_type)
}

fn shader_low_precision_flag_set(ll: &str) -> bool {
    let m = IrModule::parse(ll);
    let Ok(ei) = entry_info_of(&m) else {
        return false;
    };
    let Some(pr) = md_ref(&ei.eitems[4]) else {
        return false;
    };
    let Ok(Some(props)) = m.md_at(pr).and_then(md_items) else {
        return false;
    };
    let mut k = 0;
    while k + 1 < props.len() {
        if parse_int(&props[k]).ok() == Some(0) {
            return (parse_int(&props[k + 1]).unwrap_or(0) & 0x20) != 0;
        }
        k += 2;
    }
    false
}

fn replace_word_half(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if s[i..].starts_with("half") {
            let prev_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            let end = i + 4;
            let next_ok = end >= b.len() || !(b[end].is_ascii_alphanumeric() || b[end] == b'_');
            if prev_ok && next_ok {
                out.push_str("float");
                i = end;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn rewrite_resource_properties(line: &str) -> String {
    let needle = "%dx.types.ResourceProperties { i32 ";
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = line[pos..].find(needle) {
        let start = pos + rel;
        out.push_str(&line[pos..start]);
        let after = &line[start + needle.len()..];
        if let Some(comma) = after.find(", i32 ") {
            let a = &after[..comma];
            let after_a = &after[comma + 6..];
            if let Some(close) = after_a.find(" }") {
                let b_str = &after_a[..close];
                if a.bytes().all(|c| c.is_ascii_digit())
                    && b_str.bytes().all(|c| c.is_ascii_digit())
                {
                    let w = b_str.parse::<i64>().unwrap_or(0);
                    let new_w = if (w & 0xFF) == 8 { w + 1 } else { w };
                    let _ = write!(out, "{needle}{a}, i32 {new_w} }}");
                    pos = start + needle.len() + comma + 6 + close + 2;
                    continue;
                }
            }
        }
        out.push_str(needle);
        pos = start + needle.len();
    }
    out.push_str(&line[pos..]);
    out
}

fn parse_fpext_half_line(line: &str) -> Option<(String, String, String)> {
    let eq = line.find(" = fpext half ")?;
    let lhs = &line[..eq];
    if !lhs.trim_start().starts_with('%') {
        return None;
    }
    let after = &line[eq + " = fpext half ".len()..];
    let to_pos = after.find(" to float")?;
    let operand = after[..to_pos].trim();
    if !operand.starts_with('%') {
        return None;
    }
    let tail = &after[to_pos + " to float".len()..];
    Some((lhs.to_string(), operand.to_string(), tail.to_string()))
}

fn is_f16_dx_op_decl(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("declare ") else {
        return false;
    };
    let Some(at) = rest.find("@dx.op.") else {
        return false;
    };
    let after = &rest[at + "@dx.op.".len()..];
    let Some(paren) = after.find('(') else {
        return false;
    };
    after[..paren].ends_with(".f16")
}

/// Exact port of `refs/mesh-hybrid-cpp/src/dxil/llvm_ir.cpp::LowerNative16`.
pub fn lower_native16(ll_raw: &str) -> Result<String, DxilError> {
    let ll = strip_debug_info(ll_raw);
    if !has_native16_types(&ll) && !shader_low_precision_flag_set(&ll) {
        return Ok(ll);
    }
    let mut m = IrModule::parse(&ll);
    let ei = entry_info_of(&m)?;

    let mut new_lines = Vec::with_capacity(m.lines.len());
    for ln in &m.lines {
        if ln.starts_with("%dx.types.ResRet.f16 = type") || is_f16_dx_op_decl(ln) {
            continue;
        }
        let mut l = if let Some((lhs, op, tail)) = parse_fpext_half_line(ln) {
            format!("{lhs} = fmul float {op}, 1.000000e+00{tail}")
        } else {
            let mut s = ln.clone();
            for op in LOWER16_LOADS {
                let from = format!("@dx.op.{op}.f16(");
                if s.contains(&from) {
                    let to = format!("@dx.op.{op}.f32(");
                    s = s.replace(&from, &to);
                }
            }
            s = s.replace("%dx.types.ResRet.f16", "%dx.types.ResRet.f32");
            s = rewrite_resource_properties(&s);
            if (s.starts_with("%class.") || s.starts_with("%\"class.")) && s.contains(" = type ") {
                if let Some(eq) = s.find(" = type ") {
                    let head = &s[..eq + " = type ".len()];
                    let body = &s[eq + " = type ".len()..];
                    s = format!("{head}{}", replace_word_half(body));
                }
            }
            s
        };
        l = l.trim_end_matches('\r').to_string();
        new_lines.push(l);
    }
    m.lines = new_lines;
    m.md.clear();
    for ln in &m.lines {
        if let Some((id, body)) = parse_md_def_line(ln) {
            m.md.insert(id, body.to_string());
        }
    }
    m.next_md = m.md.keys().next_back().map(|&k| k + 1).unwrap_or(0);

    // Update resource metadata {0, 8 (F16)} -> {0, 9 (F32)}.
    let order: Vec<(i64, String)> = m.md.iter().map(|(&k, v)| (k, v.clone())).collect();
    for (id, body) in order {
        if !(body.starts_with("!{i32 ") && body.ends_with('}') && body.contains("undef")) {
            continue;
        }
        let Some(bang) = body.rfind('!') else {
            continue;
        };
        let tag_str = &body[bang + 1..body.len() - 1];
        let Ok(tag) = tag_str.parse::<i64>() else {
            continue;
        };
        if m.md.get(&tag).map(|s| s.as_str()) == Some("!{i32 0, i32 8}") {
            let new_id = m.add_md("!{i32 0, i32 9}");
            let updated = format!("{}!{new_id}}}", &body[..bang]);
            m.set_md(id, &updated)?;
        }
    }

    // Clear shader flag 0x20 (native low precision).
    if let Some(props_ref) = md_ref(&ei.eitems[4]) {
        if let Some(mut props) = md_items(m.md_at(props_ref)?)? {
            let mut k = 0;
            while k + 1 < props.len() {
                if parse_int(&props[k])? == 0 {
                    let f = parse_int(&props[k + 1])? & !0x20;
                    props[k + 1] = format!("i64 {f}");
                }
                k += 2;
            }
            m.set_md(props_ref, &format!("!{{{}}}", props.join(", ")))?;
        }
    }

    ensure_type(&mut m, "%dx.types.ResRet.f32", "{ float, float, float, float, i32 }");

    // Declare any .f32 typed load intrinsics that we introduced.
    let mut text = m.to_text();
    let mut ops_used = BTreeSet::new();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find("@dx.op.") {
        let start = pos + rel + "@dx.op.".len();
        if let Some(end_rel) = text[start..].find(".f32(") {
            let op = &text[start..start + end_rel];
            if is_lower16_load(op) {
                ops_used.insert(op.to_string());
            }
        }
        pos = start;
    }
    for op in ops_used {
        let decl_needle = format!("@dx.op.{op}.f32(");
        let declared = text
            .split('\n')
            .any(|ln| ln.starts_with("declare") && ln.contains(&decl_needle));
        if declared {
            continue;
        }
        let call_needle = format!("call %dx.types.ResRet.f32 @dx.op.{op}.f32(");
        let Some(cp) = text.find(&call_needle) else {
            continue;
        };
        let args_start = cp + call_needle.len();
        let Some(close) = text[args_start..].find(')') else {
            continue;
        };
        let args_raw = &text[args_start..args_start + close];
        let arg_tys: Vec<&str> = args_raw
            .split(',')
            .map(|part| {
                let pt = part.trim();
                pt.rfind(' ').map(|sp| &pt[..sp]).unwrap_or(pt)
            })
            .collect();
        let ro = attr_group(&mut m, "nounwind readonly");
        m.lines.push(format!(
            "declare %dx.types.ResRet.f32 @dx.op.{op}.f32({}) #{ro}",
            arg_tys.join(", ")
        ));
        text = m.to_text();
    }

    // Verify no real half/i16 types remain inside the entry function body.
    if let Some(p) = text.find("define void @") {
        let line_end = text[p..].find('\n').map(|r| p + r).unwrap_or(text.len());
        let def_line = &text[p..line_end];
        if def_line.contains("() {") {
            let body_start = (line_end + 1).min(text.len());
            let body_end = text[body_start..]
                .find("\n}")
                .map(|r| body_start + r)
                .unwrap_or(text.len());
            for line in text[body_start..body_end].split('\n') {
                if line_has_real_native16_type(line) {
                    let t: String = line.trim().chars().take(160).collect();
                    return Err(DxilError::Unsupported(format!(
                        "native 16-bit ops other than typed loads: {t}"
                    )));
                }
            }
        }
    }

    Ok(text)
}

// ---------------------------------------------------------------------------
// Payload struct flattening (shared by convert_as and convert_ms)
// ---------------------------------------------------------------------------

pub fn lookup_struct_def(lines: &[String], struct_ty: &str) -> Option<String> {
    let needle = format!("{struct_ty} = type {{");
    for ln in lines {
        let t = ln.trim();
        if t.starts_with(&needle) {
            let open = t.find('{')?;
            let close = t.rfind('}')?;
            if close > open {
                return Some(t[open + 1..close].trim().to_string());
            }
        }
    }
    None
}

pub fn split_struct_members(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in body.char_indices() {
        match ch {
            '{' | '[' | '<' => depth += 1,
            '}' | ']' | '>' => depth -= 1,
            ',' if depth == 0 => {
                let p = body[start..i].trim();
                if !p.is_empty() {
                    parts.push(p.to_string());
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = body[start..].trim();
    if !last.is_empty() {
        parts.push(last.to_string());
    }
    parts
}

fn parse_array_type(ty: &str) -> Option<(i32, String)> {
    let inner = ty.strip_prefix('[')?.strip_suffix(']')?;
    let x_pos = inner.find('x')?;
    let count = inner[..x_pos].trim().parse::<i32>().ok()?;
    let elem = inner[x_pos + 1..].trim().to_string();
    if elem.is_empty() || count < 0 {
        return None;
    }
    Some((count, elem))
}

pub fn collect_payload_fields(
    lines: &[String],
    ty_raw: &str,
    path: &mut Vec<i32>,
    dword_cursor: &mut i32,
    out: &mut Vec<PayloadField>,
    depth: usize,
) -> Result<(), DxilError> {
    if depth > 8 {
        return Err(DxilError::InvalidIr(format!(
            "payload struct nesting too deep: {ty_raw}"
        )));
    }
    let ty = ty_raw.trim();
    if ty == "i32" || ty == "float" {
        out.push(PayloadField {
            gep_path: path.clone(),
            scalar_ty: ty.to_string(),
            array_len: 0,
            dword_offset: *dword_cursor,
        });
        *dword_cursor += 1;
        return Ok(());
    }
    if let Some((count, inner)) = parse_array_type(ty) {
        if inner == "i32" || inner == "float" {
            out.push(PayloadField {
                gep_path: path.clone(),
                scalar_ty: inner,
                array_len: count,
                dword_offset: *dword_cursor,
            });
            *dword_cursor = dword_cursor
                .checked_add(count)
                .ok_or_else(|| DxilError::InvalidIr("payload dword cursor overflow".into()))?;
            return Ok(());
        }
        for i in 0..count {
            path.push(i);
            collect_payload_fields(lines, &inner, path, dword_cursor, out, depth + 1)?;
            path.pop();
        }
        return Ok(());
    }
    if ty.starts_with('%') {
        let body = lookup_struct_def(lines, ty).ok_or_else(|| {
            DxilError::InvalidIr(format!("payload struct definition not found: {ty}"))
        })?;
        for (i, member) in split_struct_members(&body).into_iter().enumerate() {
            path.push(i as i32);
            collect_payload_fields(lines, &member, path, dword_cursor, out, depth + 1)?;
            path.pop();
        }
        return Ok(());
    }
    Err(DxilError::Unsupported(format!(
        "unsupported payload field type: {ty}"
    )))
}

pub fn format_gep_indices(path: &[i32], extra_idx: &str) -> String {
    let mut s = String::from("i32 0");
    for &idx in path {
        let _ = write!(s, ", i32 {idx}");
    }
    if !extra_idx.is_empty() {
        let _ = write!(s, ", i32 {extra_idx}");
    }
    s
}

/// Checks VS output signature compatibility against PS input signature.
pub fn check_linkage(vs_ll_raw: &str, ps_ll_raw: &str) -> Result<Vec<String>, DxilError> {
    let mut problems = Vec::new();
    let vs = IrModule::parse(&strip_debug_info(vs_ll_raw));
    let vs_ei = entry_info_of(&vs)?;
    let vouts = parse_sig_elements(&vs, md_ref(&vs_ei.sig[1]))?;
    let mut map: BTreeMap<(String, Vec<i64>), SigElem> = BTreeMap::new();
    for e in vouts {
        map.insert((e.name.to_ascii_uppercase(), e.sem_idx.clone()), e);
    }

    let ps = IrModule::parse(&strip_debug_info(ps_ll_raw));
    let ps_ei = entry_info_of(&ps)?;
    let pins = parse_sig_elements(&ps, md_ref(&ps_ei.sig[0]))?;

    for e in pins {
        if is_system_generated_ps_input(&e.name) {
            continue;
        }
        let key = (e.name.to_ascii_uppercase(), e.sem_idx.clone());
        let sem_str = format!(
            "[{}]",
            e.sem_idx
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        match map.get(&key) {
            None => problems.push(format!("{}{sem_str} missing", e.name)),
            Some(vo) if vo.start_row != e.start_row || vo.start_col != e.start_col => {
                problems.push(format!(
                    "{}{sem_str} at {}.{} vs PS {}.{}",
                    e.name, vo.start_row, vo.start_col, e.start_row, e.start_col
                ));
            }
            _ => {}
        }
    }
    Ok(problems)
}

/// Convenience helper: extracts the DXIL LLVM 3.7 bitcode from a DXBC container
/// and disassembles it to `.ll` text in pure Rust.
pub fn disassemble_dxbc_to_ll(dxbc: &[u8]) -> Result<String, DxilError> {
    let container = crate::dxbc::DxbcContainer::parse(dxbc)?;
    let (_hdr, bc) = container.dxil_bitcode()?;
    let bs = Bitstream::parse(bc)?;
    let module = BitcodeModule::decode(&bs)?;
    module.to_llvm_ir_text()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxbc::{null_vs_bytecode, DxbcContainer};

    #[test]
    fn decodes_null_vs_bitcode_to_valid_ll() {
        let raw = null_vs_bytecode();
        let c = DxbcContainer::parse(&raw).unwrap();
        let (_hdr, bc) = c.dxil_bitcode().unwrap();
        let bs = Bitstream::parse(bc).unwrap();
        let m = BitcodeModule::decode(&bs).unwrap();
        let ll = m.to_llvm_ir_text().unwrap();
        assert!(ll.contains("define void @main()"), "missing main:\n{ll}");
        assert!(ll.contains("!dx.shaderModel"), "missing shaderModel:\n{ll}");
        assert!(ll.contains("!dx.entryPoints"), "missing entryPoints:\n{ll}");
        assert!(ll.contains("SV_Position"), "missing SV_Position:\n{ll}");
        assert!(ll.contains("storeOutput"), "missing storeOutput:\n{ll}");
    }

    #[test]
    fn native16_detection_ignores_comments_strings_and_ssa() {
        assert!(!has_native16_types("!0 = !{\"half\"}\n; half i16\n%.i16 = add i32 0, 1\n"));
        assert!(!has_native16_types("target datalayout = \"i16:16\"\n"));
        assert!(has_native16_types("define half @f(half %x) { ret half %x }\n"));
        assert!(has_native16_types("  %a = load i16, i16* %p\n"));
    }

    #[test]
    fn strip_debug_info_keeps_dxil_metadata() {
        let src = "\
define void @main() {\n\
  call void @llvm.dbg.value(metadata i32 0, i64 0, metadata !10, metadata !11), !dbg !12\n\
  ret void, !dbg !12\n\
}\n\
!llvm.dbg.cu = !{!20}\n\
!dx.shaderModel = !{!1}\n\
!1 = !{!\"ms\", i32 6, i32 5}\n\
!10 = !DILocalVariable(tag: 256)\n\
!11 = !DIExpression()\n\
!12 = !DILocation(line: 1)\n\
!20 = !DICompileUnit(language: 1)\n";
        let out = strip_debug_info(src);
        assert!(!out.contains("llvm.dbg"));
        assert!(!out.contains("!dbg"));
        assert!(!out.contains("!DILocalVariable"));
        assert!(!out.contains("!DICompileUnit"));
        assert!(out.contains("!dx.shaderModel"));
        assert!(out.contains("!1 = !{!\"ms\", i32 6, i32 5}"));
    }

    #[test]
    fn payload_field_flattening_handles_nested_structs_and_arrays() {
        let lines = vec![
            "%struct.Sub = type { i32, float }".into(),
            "%struct.Payload = type { [8 x i32], %struct.Sub, [2 x [4 x i32]] }".into(),
        ];
        let mut path = Vec::new();
        let mut cur = 0;
        let mut fields = Vec::new();
        collect_payload_fields(&lines, "%struct.Payload", &mut path, &mut cur, &mut fields, 0)
            .unwrap();
        assert_eq!(fields.len(), 5);
        assert_eq!(fields[0].dword_offset, 0);
        assert_eq!(fields[0].array_len, 8);
        assert_eq!(fields[1].dword_offset, 8);
        assert_eq!(fields[1].scalar_ty, "i32");
        assert_eq!(fields[2].dword_offset, 9);
        assert_eq!(fields[2].scalar_ty, "float");
        assert_eq!(fields[3].dword_offset, 10);
        assert_eq!(fields[4].dword_offset, 14);
        assert_eq!(cur, 18);
    }

    #[test]
    fn decode_sign_rotated_value_matches_llvm37() {
        assert_eq!(decode_signed_vbr_exact(0), 0);
        assert_eq!(decode_signed_vbr_exact(1), i64::MIN);
        assert_eq!(decode_signed_vbr_exact(2), 1);
        assert_eq!(decode_signed_vbr_exact(3), -1);
        assert_eq!(decode_signed_vbr_exact(4), 2);
        assert_eq!(decode_signed_vbr_exact(5), -2);
        assert_eq!(decode_signed_vbr_exact(6), 3);
        assert_eq!(decode_signed_vbr_exact(7), -3);
    }
}

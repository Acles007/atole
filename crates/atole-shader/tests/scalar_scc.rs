//! SCC of the signed scalar adds (`s_add_i32`, `s_sub_i32`, `s_addk_i32`):
//! the signed overflow of the operation (GFX10 ISA), which a later
//! instruction may read like any other SCC.

use larp_shader::dxbc::Container;
use larp_shader::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use larp_shader::{emit, io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

fn sop2(opcode: u32, dst: u32, src0: u32, src1: u32) -> u32 {
    0x8000_0000 | opcode << 23 | dst << 16 | src1 << 8 | src0
}

fn sopk(opcode: u32, dst: u32, imm: u16) -> u32 {
    0xB000_0000 | opcode << 23 | dst << 16 | u32::from(imm)
}

fn s_mov_b32(sdst: u32, src0: u32) -> u32 {
    0xBE80_0000 | sdst << 16 | 0x03 << 8 | src0
}

fn s_load_dwordx4(dst: u32, base: u32) -> [u32; 2] {
    [0x3D << 26 | 0x02 << 18 | dst << 6 | (base >> 1), 125 << 25]
}

fn v_mov(dst: u32, src: u32) -> u32 {
    0x7E00_0200 | dst << 17 | src
}

/// A compute program that makes SCC with `make`, picks 1 or 0 by it
/// (`s_cselect_b32`) and stores the pick through a raw buffer view.
fn assert_translates(what: &str, make: &[u32]) {
    const S_CSELECT_B32: u32 = 0x0a;
    let mut words = vec![s_mov_b32(5, 0x80)];
    words.extend_from_slice(&s_load_dwordx4(8, 4));
    words.extend_from_slice(make);
    // 129: the inline constant 1, 128: 0.
    words.push(sop2(S_CSELECT_B32, 6, 129, 128));
    words.push(v_mov(0, 6));
    // buffer_store_dword v0, off, s[8:11], 0
    words.extend([0x38 << 26 | 0x1C << 18, 0x80 << 24 | (8 >> 2) << 16]);
    words.push(S_ENDPGM);

    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let c = Container {
        digest: [0; 16],
        version: (0, 0),
        size: 0,
        parts: Vec::new(),
        raw: &[],
    };
    let shader = emit::emit(&c, &native, &p, &st, &io, &res)
        .unwrap_or_else(|e| panic!("{what} followed by a read of its SCC: {e}"));
    if let Ok(mut v) =
        emit::validator::Validator::load(emit::validator::Validator::default_path().as_deref())
    {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy)
            .unwrap_or_else(|e| panic!("{what} DXIL validation failed: {e}"));
    }
}

#[test]
fn signed_scalar_add_sets_scc() {
    const S_ADD_I32: u32 = 0x02;
    assert_translates("s_add_i32", &[sop2(S_ADD_I32, 7, 0, 1)]);
}

#[test]
fn signed_scalar_sub_sets_scc() {
    const S_SUB_I32: u32 = 0x03;
    assert_translates("s_sub_i32", &[sop2(S_SUB_I32, 7, 0, 1)]);
}

#[test]
fn signed_scalar_addk_sets_scc() {
    const S_ADDK_I32: u32 = 0x0f;
    assert_translates("s_addk_i32", &[s_mov_b32(7, 0), sopk(S_ADDK_I32, 7, 0x8000)]);
}

/// The emitted test, `((a ^ r) & (b ^ r)) < 0` for an add and
/// `((a ^ b) & (a ^ r)) < 0` for a subtraction (`r` the wrapped result),
/// against Rust's own overflow on the values around the edges.
#[test]
fn overflow_rule_matches_wrapping_arithmetic() {
    let edges = [
        0,
        1,
        2,
        -1,
        -2,
        i32::MAX,
        i32::MAX - 1,
        i32::MIN,
        i32::MIN + 1,
        0x4000_0000,
        -0x4000_0000,
        -0x8000,
        0x7FFF,
    ];
    for a in edges {
        for b in edges {
            let r = a.wrapping_add(b);
            assert_eq!(
                (a ^ r) & (b ^ r) < 0,
                a.checked_add(b).is_none(),
                "{a} + {b}"
            );
            let r = a.wrapping_sub(b);
            assert_eq!(
                (a ^ b) & (a ^ r) < 0,
                a.checked_sub(b).is_none(),
                "{a} - {b}"
            );
        }
    }
}

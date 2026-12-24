//! Negative / deterministic fuzz tests ensuring malformed DXBC containers,
//! truncated bitcode, invalid abbrevs, extreme payloads, and invalid topologies
//! always return `Err(...)` and never panic.

#![forbid(unsafe_code)]

use mh_dxil::bitcode::Bitstream;
use mh_dxil::convert_as::{convert_as, convert_as_from_dxbc};
use mh_dxil::convert_ms::{convert_ms, convert_ms_from_dxbc, ConvertMsOptions};
use mh_dxil::dxbc::{
    dxbc_md5, null_vs_bytecode, parse_dxil_part, parse_psv0, parse_rdef_header, parse_sig1,
    DxbcContainer,
};
use mh_dxil::ir::BitcodeModule;
use mh_dxil::meta::{
    extract_as_info_from_dxbc, extract_ms_meta_from_dxbc, is_supported_output_topology,
    parse_as_info, parse_ms_disassembly, validate_variant_basic, VariantMeta,
    K_DRAW_ARGS_OFFSET, K_TRASH_OFFSET, VARIANT_FLAG_AVAILABLE, VARIANT_FLAG_NAN_SANITIZED,
};

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = (self.next() & 0xFF) as u8;
        }
    }
}

#[test]
fn truncated_and_corrupt_dxbc_headers() {
    let raw = null_vs_bytecode();
    for len in 0..64 {
        assert!(DxbcContainer::parse(&raw[..len]).is_err());
    }
    assert!(dxbc_md5(&[]).is_err());
    assert!(dxbc_md5(&raw[..19]).is_err());

    // part_count > MAX_DXBC_PARTS (64)
    let mut bad = raw.clone();
    bad[28..32].copy_from_slice(&65u32.to_le_bytes());
    assert!(DxbcContainer::parse(&bad).is_err());

    // total_size larger than buffer
    let mut bad2 = raw.clone();
    bad2[24..28].copy_from_slice(&((raw.len() + 16) as u32).to_le_bytes());
    assert!(DxbcContainer::parse(&bad2).is_err());

    // part offset out of bounds
    let mut bad3 = raw.clone();
    bad3[32..36].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    assert!(DxbcContainer::parse(&bad3).is_err());

    // chunk parsers on empty/short slices
    assert!(parse_dxil_part(&[]).is_err());
    assert!(parse_dxil_part(&[0u8; 23]).is_err());
    assert!(parse_psv0(&[]).is_err());
    assert!(parse_psv0(&[0u8; 4]).is_err());
    assert!(parse_sig1(&[]).is_err());
    assert!(parse_sig1(&[0xFFu8; 8]).is_err());
    assert!(parse_rdef_header(&[0u8; 16]).is_err());
}

#[test]
fn corrupted_bitcode_and_invalid_abbrevs_never_panic() {
    let raw = null_vs_bytecode();
    let c = DxbcContainer::parse(&raw).unwrap();
    let (_hdr, bc) = c.dxil_bitcode().unwrap();

    // Every single prefix (except bare 4-byte magic with 0 blocks) fails cleanly.
    for len in (0..4).chain(5..bc.len()) {
        assert!(Bitstream::parse(&bc[..len]).is_err());
    }

    // Mutate single bytes across the entire NullVs bitcode stream.
    let mut rng = XorShift64(0xCAFE_BABE_DEAD_BEEF);
    for _ in 0..500 {
        let mut mut_bc = bc.to_vec();
        let idx = (rng.next() as usize) % mut_bc.len();
        mut_bc[idx] ^= ((rng.next() % 255) + 1) as u8;
        if let Ok(bs) = Bitstream::parse(&mut_bc) {
            let _ = bs.emit();
            let _ = BitcodeModule::decode(&bs);
        }
    }

    // Pure random buffers with valid DXBC or BC magic.
    for _ in 0..300 {
        let sz = (rng.next() % 256) as usize;
        let mut buf = vec![0u8; sz];
        rng.fill(&mut buf);
        if sz >= 4 && (rng.next() & 1) == 0 {
            buf[0..4].copy_from_slice(b"BC\xc0\xde");
        }
        if let Ok(bs) = Bitstream::parse(&buf) {
            let _ = BitcodeModule::decode(&bs);
        }
        let _ = extract_ms_meta_from_dxbc(&buf);
        let _ = extract_as_info_from_dxbc(&buf);
        let _ = convert_ms_from_dxbc(&buf, None, &ConvertMsOptions::fallback(false, 0));
        let _ = convert_as_from_dxbc(&buf, 1024);
    }

    // Invalid abbrev encoding (6 is reserved) and oversized subblock word count.
    let bad_abbrev = [0x42, 0x43, 0xC0, 0xDE, 0x02, 0x05, 0x00, 0x00];
    assert!(Bitstream::parse(&bad_abbrev).is_err());
    let huge_subblock = [
        0x42, 0x43, 0xC0, 0xDE, 0x21, 0x0C, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x7F,
    ];
    assert!(Bitstream::parse(&huge_subblock).is_err());
}

#[test]
fn extreme_payloads_topologies_and_meta_bounds() {
    for bad_topo in [0u16, 1, 4, 99, u16::MAX] {
        assert!(!is_supported_output_topology(bad_topo));
    }
    assert!(is_supported_output_topology(2));
    assert!(is_supported_output_topology(3));

    let bad_as_ll = "\
!dx.shaderModel = !{!0}\n\
!dx.entryPoints = !{!1}\n\
!0 = !{!\"as\", i32 6, i32 5}\n\
!1 = !{void ()* @main, !\"main\", null, null, !2}\n\
!2 = !{i32 0, i64 0, i32 10, !3}\n\
!3 = !{!4, i32 16385}\n\
!4 = !{i32 32, i32 1, i32 1}\n";
    assert!(parse_as_info(bad_as_ll).is_err());
    assert!(convert_as(bad_as_ll, 1024).is_err());

    let bad_topo_ms = "\
!dx.shaderModel = !{!0}\n\
!dx.entryPoints = !{!1}\n\
!0 = !{!\"ms\", i32 6, i32 5}\n\
!1 = !{void ()* @main, !\"main\", !2, null, !5}\n\
!2 = !{null, !3, null}\n\
!3 = !{!4}\n\
!4 = !{i32 0, !\"SV_Position\", i8 9, i8 3, !7, i8 4, i32 1, i8 4, i32 0, i8 0, !8}\n\
!5 = !{i32 0, i64 0, i32 9, !6}\n\
!6 = !{!9, i32 64, i32 126, i32 0, i32 0}\n\
!7 = !{i32 0}\n\
!8 = !{i32 3, i32 15}\n\
!9 = !{i32 128, i32 1, i32 1}\n";
    assert!(parse_ms_disassembly(bad_topo_ms).is_err());
    assert!(convert_ms(bad_topo_ms, None, &ConvertMsOptions::fallback(false, 0)).is_err());

    // Overflowing VariantMeta values must be rejected cleanly.
    let overflow_vm = VariantMeta {
        max_verts: 256,
        max_prims: 256,
        vertex_bytes: u32::MAX,
        max_groups: u32::MAX,
        idx_region: 0,
        draw_args_offset: K_DRAW_ARGS_OFFSET,
        trash_offset: K_TRASH_OFFSET,
        numthreads_x: 128,
        numthreads_y: 1,
        numthreads_z: 1,
        index_size: 4,
        flags: VARIANT_FLAG_AVAILABLE | VARIANT_FLAG_NAN_SANITIZED,
        cs_size: 100,
        vs_size: 200,
        ..Default::default()
    };
    assert!(validate_variant_basic(&overflow_vm, false).is_err());
}

//! Synthetic API smoke test for the ported GFX10 -> DXIL translator crate.
//! Uses no title data: only in-memory bytes and public crate helpers.

use larp_shader::emit;
use larp_shader::emit::key::{SOURCES_DIGEST, manifest, program_id};

#[test]
fn sources_and_build_digest_are_populated() {
    let sources = larp_shader::sources();
    assert!(!sources.is_empty());
    assert!(sources.iter().any(|s| s.contains("enum ShaderError")));
    assert_eq!(SOURCES_DIGEST.len(), 64);
    assert!(SOURCES_DIGEST.bytes().all(|b| b.is_ascii_hexdigit()));
    // No translation table is embedded: source keys are used.
    assert!(manifest().is_none());
}

#[test]
fn container_digest_is_deterministic_and_content_sensitive() {
    // Synthetic bytes shaped like a DXBC header + body; not a real shader.
    let mut a = vec![0u8; 64];
    a[..4].copy_from_slice(b"DXBC");
    let mut b = a.clone();
    b[24] ^= 0x5a;

    let da = emit::container_digest(&a);
    assert_eq!(emit::container_digest(&a), da);
    assert_ne!(emit::container_digest(&b), da);
    assert_eq!(emit::container_digest(&[]), emit::container_digest(&[]));
    assert_ne!(emit::container_digest(&[]), da);
}

#[test]
fn blake3_program_id_matches_direct_hash() {
    let container = b"synthetic-atole-shader-container";
    let full = blake3::hash(container);
    let expected = u64::from_be_bytes(full.as_bytes()[..8].try_into().unwrap());
    assert_eq!(program_id(container), expected);
    assert_ne!(program_id(container), program_id(b"other"));
}

#[test]
fn zlib_inflate_handles_a_synthetic_stored_stream() {
    // zlib wrapper + single stored block for "hello" + Adler-32.
    let stream = [
        0x78, 0x01, 0x01, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o', 0x06, 0x2c, 0x02,
        0x15,
    ];
    let mut out = [0u8; 16];
    let mut inflate = zlib_rs::Inflate::new(true, 15);
    let status = inflate
        .decompress(&stream, &mut out, zlib_rs::InflateFlush::NoFlush)
        .unwrap();
    assert_eq!(status, zlib_rs::Status::StreamEnd);
    assert_eq!(inflate.total_out(), 5);
    assert_eq!(&out[..5], b"hello");
}

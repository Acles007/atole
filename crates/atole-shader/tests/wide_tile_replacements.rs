//! The native and replacement shaders share one tile buffer. Pin each changed
//! expression as a full trimmed line so a partial revert cannot silently mix
//! layouts. Other fields in these shaders also use eight-bit masks and shifts.

use std::fs;
use std::path::Path;

/// The single writer: packs the tile word back into the buffer.
const WRITER: &str = "b8f3f7979d6bbc50.compute.hlsl";

/// The replacement shaders that access the tile list.
const SHADERS: [&str; 16] = [
    "1250dc0656b3c091.compute.hlsl",
    "17829ac71aab4e8d.compute.hlsl",
    "191ecaed66eea3b1.compute.hlsl",
    "221925bf9ed4e06e.compute.hlsl",
    "22f3f0f74693bff9.compute.hlsl",
    "534b3645dd344ab2.compute.hlsl",
    "693d1d787d4a22eb.compute.hlsl",
    "7ec122fc9eedf367.compute.hlsl",
    "813783478ebb80e6.compute.hlsl",
    "a1b20bc47e3c9597.compute.hlsl",
    "a41f0b553a07e79d.compute.hlsl",
    "afeea48bbb9913ad.compute.hlsl",
    WRITER,
    "e8c962358d862e3f.compute.hlsl",
    "fb515ca95d694c18.compute.hlsl",
    "ffd9788ba9fec033.compute.hlsl",
];

/// Every line the port changed: (file, pre-port line, post-port line).
/// 46 sites - three decode lines per reader, one pack line for the writer.
const SITES: &[(&str, &str, &str)] = &[
    ("1250dc0656b3c091.compute.hlsl",
        "_236 = (_225 >> 16u) & 65535u;",
        "_236 = ((_225 >> 16u) & 65535u) | 1u;"),
    ("1250dc0656b3c091.compute.hlsl",
        "_237 = ((_225 >> 8u) & 255u) << 4u;",
        "_237 = ((_225 >> 9u) & 255u) << 4u;"),
    ("1250dc0656b3c091.compute.hlsl",
        "_238 = (_225 & 255u) << 4u;",
        "_238 = (_225 & 511u) << 4u;"),
    ("17829ac71aab4e8d.compute.hlsl",
        "uint _240 = ((_234 & 255u) << 4u) | (12u & (((_91 & 1u) | (6u & _111)) << 2u));",
        "uint _240 = ((_234 & 511u) << 4u) | (12u & (((_91 & 1u) | (6u & _111)) << 2u));"),
    ("17829ac71aab4e8d.compute.hlsl",
        "uint _242 = (((_234 >> 8u) & 255u) << 4u) | (12u & (_91 << 1u));",
        "uint _242 = (((_234 >> 9u) & 255u) << 4u) | (12u & (_91 << 1u));"),
    ("17829ac71aab4e8d.compute.hlsl",
        "uint _334 = _234 >> 16u;",
        "uint _334 = (_234 >> 16u) | 1u;"),
    ("191ecaed66eea3b1.compute.hlsl",
        "tile_x = (tile & 0xffu) << 4u;",
        "tile_x = (tile & 0x1ffu) << 4u;"),
    ("191ecaed66eea3b1.compute.hlsl",
        "tile_y = ((tile >> 8u) & 0xffu) << 4u;",
        "tile_y = ((tile >> 9u) & 0xffu) << 4u;"),
    ("191ecaed66eea3b1.compute.hlsl",
        "tile_flags = tile >> 16u;",
        "tile_flags = (tile >> 16u) | 1u;"),
    ("221925bf9ed4e06e.compute.hlsl",
        "_234 = (_223 >> 16u) & 65535u;",
        "_234 = ((_223 >> 16u) & 65535u) | 1u;"),
    ("221925bf9ed4e06e.compute.hlsl",
        "_235 = ((_223 >> 8u) & 255u) << 4u;",
        "_235 = ((_223 >> 9u) & 255u) << 4u;"),
    ("221925bf9ed4e06e.compute.hlsl",
        "_236 = (_223 & 255u) << 4u;",
        "_236 = (_223 & 511u) << 4u;"),
    ("22f3f0f74693bff9.compute.hlsl",
        "_238 = (_227 >> 16u) & 65535u;",
        "_238 = ((_227 >> 16u) & 65535u) | 1u;"),
    ("22f3f0f74693bff9.compute.hlsl",
        "_239 = (_227 & 255u) << 4u;",
        "_239 = (_227 & 511u) << 4u;"),
    ("22f3f0f74693bff9.compute.hlsl",
        "_240 = ((_227 >> 8u) & 255u) << 4u;",
        "_240 = ((_227 >> 9u) & 255u) << 4u;"),
    ("534b3645dd344ab2.compute.hlsl",
        "_231 = (_220 >> 16u) & 65535u;",
        "_231 = ((_220 >> 16u) & 65535u) | 1u;"),
    ("534b3645dd344ab2.compute.hlsl",
        "_232 = ((_220 >> 8u) & 255u) << 4u;",
        "_232 = ((_220 >> 9u) & 255u) << 4u;"),
    ("534b3645dd344ab2.compute.hlsl",
        "_233 = (_220 & 255u) << 4u;",
        "_233 = (_220 & 511u) << 4u;"),
    ("693d1d787d4a22eb.compute.hlsl",
        "_243 = (_232 >> 16u) & 65535u;",
        "_243 = ((_232 >> 16u) & 65535u) | 1u;"),
    ("693d1d787d4a22eb.compute.hlsl",
        "_244 = (_232 & 255u) << 4u;",
        "_244 = (_232 & 511u) << 4u;"),
    ("693d1d787d4a22eb.compute.hlsl",
        "_245 = ((_232 >> 8u) & 255u) << 4u;",
        "_245 = ((_232 >> 9u) & 255u) << 4u;"),
    ("7ec122fc9eedf367.compute.hlsl",
        "_238 = (_227 >> 16u) & 65535u;",
        "_238 = ((_227 >> 16u) & 65535u) | 1u;"),
    ("7ec122fc9eedf367.compute.hlsl",
        "_239 = ((_227 >> 8u) & 255u) << 4u;",
        "_239 = ((_227 >> 9u) & 255u) << 4u;"),
    ("7ec122fc9eedf367.compute.hlsl",
        "_240 = (_227 & 255u) << 4u;",
        "_240 = (_227 & 511u) << 4u;"),
    ("813783478ebb80e6.compute.hlsl",
        "_231 = (_220 >> 16u) & 65535u;",
        "_231 = ((_220 >> 16u) & 65535u) | 1u;"),
    ("813783478ebb80e6.compute.hlsl",
        "_232 = ((_220 >> 8u) & 255u) << 4u;",
        "_232 = ((_220 >> 9u) & 255u) << 4u;"),
    ("813783478ebb80e6.compute.hlsl",
        "_233 = (_220 & 255u) << 4u;",
        "_233 = (_220 & 511u) << 4u;"),
    ("a1b20bc47e3c9597.compute.hlsl",
        "_203 = (_192 >> 16u) & 65535u;",
        "_203 = ((_192 >> 16u) & 65535u) | 1u;"),
    ("a1b20bc47e3c9597.compute.hlsl",
        "_204 = ((_192 >> 8u) & 255u) << 4u;",
        "_204 = ((_192 >> 9u) & 255u) << 4u;"),
    ("a1b20bc47e3c9597.compute.hlsl",
        "_205 = (_192 & 255u) << 4u;",
        "_205 = (_192 & 511u) << 4u;"),
    ("a41f0b553a07e79d.compute.hlsl",
        "_240 = (_229 >> 16u) & 65535u;",
        "_240 = ((_229 >> 16u) & 65535u) | 1u;"),
    ("a41f0b553a07e79d.compute.hlsl",
        "_241 = ((_229 >> 8u) & 255u) << 4u;",
        "_241 = ((_229 >> 9u) & 255u) << 4u;"),
    ("a41f0b553a07e79d.compute.hlsl",
        "_242 = (_229 & 255u) << 4u;",
        "_242 = (_229 & 511u) << 4u;"),
    ("afeea48bbb9913ad.compute.hlsl",
        "uint _242 = ((_236 & 255u) << 4u) | (12u & (((_91 & 1u) | (6u & _111)) << 2u));",
        "uint _242 = ((_236 & 511u) << 4u) | (12u & (((_91 & 1u) | (6u & _111)) << 2u));"),
    ("afeea48bbb9913ad.compute.hlsl",
        "uint _244 = (((_236 >> 8u) & 255u) << 4u) | (12u & (_91 << 1u));",
        "uint _244 = (((_236 >> 9u) & 255u) << 4u) | (12u & (_91 << 1u));"),
    ("afeea48bbb9913ad.compute.hlsl",
        "uint _338 = _236 >> 16u;",
        "uint _338 = (_236 >> 16u) | 1u;"),
    ("b8f3f7979d6bbc50.compute.hlsl",
        "uint value = (y << 8u) | x | (word << 16u);",
        "uint value = x | (y << 9u) | ((word << 16u) & 0xfffe0000u);"),
    ("e8c962358d862e3f.compute.hlsl",
        "_205 = (_194 >> 16u) & 65535u;",
        "_205 = ((_194 >> 16u) & 65535u) | 1u;"),
    ("e8c962358d862e3f.compute.hlsl",
        "_206 = ((_194 >> 8u) & 255u) << 4u;",
        "_206 = ((_194 >> 9u) & 255u) << 4u;"),
    ("e8c962358d862e3f.compute.hlsl",
        "_207 = (_194 & 255u) << 4u;",
        "_207 = (_194 & 511u) << 4u;"),
    ("fb515ca95d694c18.compute.hlsl",
        "_236 = (_225 >> 16u) & 65535u;",
        "_236 = ((_225 >> 16u) & 65535u) | 1u;"),
    ("fb515ca95d694c18.compute.hlsl",
        "_237 = ((_225 >> 8u) & 255u) << 4u;",
        "_237 = ((_225 >> 9u) & 255u) << 4u;"),
    ("fb515ca95d694c18.compute.hlsl",
        "_238 = (_225 & 255u) << 4u;",
        "_238 = (_225 & 511u) << 4u;"),
    ("ffd9788ba9fec033.compute.hlsl",
        "_245 = (_234 >> 16u) & 65535u;",
        "_245 = ((_234 >> 16u) & 65535u) | 1u;"),
    ("ffd9788ba9fec033.compute.hlsl",
        "_246 = ((_234 >> 8u) & 255u) << 4u;",
        "_246 = ((_234 >> 9u) & 255u) << 4u;"),
    ("ffd9788ba9fec033.compute.hlsl",
        "_247 = (_234 & 255u) << 4u;",
        "_247 = (_234 & 511u) << 4u;"),
];

fn dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace")
}

fn trimmed_lines(name: &str) -> Vec<String> {
    let text = fs::read_to_string(dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    text.replace("\r\n", "\n").lines().map(|l| l.trim().to_string()).collect()
}

#[test]
fn the_pins_cover_one_writer_and_fifteen_readers() {
    let names: std::collections::HashSet<_> = SHADERS.into_iter().collect();
    assert_eq!(names.len(), 16);
    assert_eq!(SITES.len(), 46);
    for name in SHADERS {
        let count = SITES.iter().filter(|(file, _, _)| *file == name).count();
        assert_eq!(count, if name == WRITER { 1 } else { 3 }, "{name}");
    }
}

#[test]
fn every_site_carries_the_ported_line_and_none_of_the_old() {
    for name in SHADERS {
        let lines = trimmed_lines(name);
        for &(_, old, new) in SITES.iter().filter(|(file, _, _)| *file == name) {
            assert!(!lines.iter().any(|l| l == old), "{name} still carries {old:?}");
            let hits = lines.iter().filter(|l| *l == new).count();
            assert_eq!(hits, 1, "{name} must carry {new:?} exactly once");
        }
    }
}

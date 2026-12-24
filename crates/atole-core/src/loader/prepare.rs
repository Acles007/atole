//! Turns a title's image into something the Windows loader maps but does not
//! run. Pure byte manipulation, so it is testable on any host.
//!
//! Ported from `refs/vodka` `crates/larp-loader/src/prepare.rs` (v0.9.2),
//! replacing BLAKE3 with a local non-cryptographic FNV-1a fingerprint.

use crate::pe::layout::{self, dir, dll_flags, file_flags};
use crate::pe::ImageInfo;

use super::LoaderError;

/// A patched copy of an image plus everything we need from the original.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    /// Parsed from the *original* bytes: imports, TLS callbacks and entry
    /// point as the title expects them.
    pub info: ImageInfo,
    /// The patched bytes to hand to the Windows loader.
    pub bytes: Vec<u8>,
    /// Deterministic local 128-bit FNV-1a fingerprint of the original bytes,
    /// used only to name the prepared copy. This is a non-cryptographic file
    /// fingerprint, not the upstream BLAKE3 build id.
    pub original_hash: [u8; 16],
}

impl PreparedImage {
    /// File name for the patched copy, unique per original build.
    pub fn file_name(&self) -> String {
        format!("atole-image-{}.dll", self.hash_hex())
    }

    /// Lowercase 32-character hex of [`Self::original_hash`].
    pub fn hash_hex(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(self.original_hash.len() * 2);
        for byte in self.original_hash {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

/// Produces the patched copy. The changes are:
///
/// * `IMAGE_FILE_DLL` set, entry point cleared: the OS maps it like a DLL
///   and calls nothing;
/// * import directory points to its empty terminator and the bound-import
///   directory is cleared: we bind the original slots using `info.imports`;
/// * TLS callback pointer cleared: the OS still allocates static TLS for
///   the image, but callbacks only run when we call them (after binding);
///   its base relocation is made a no-op so the 0 survives a rebase;
/// * `FORCE_INTEGRITY` cleared, checksum zeroed: the copy is unsigned.
pub fn prepare(original: &[u8]) -> Result<PreparedImage, LoaderError> {
    let info = ImageInfo::parse(original)?;
    prepare_with_info(original, info)
}

/// Patches `original` using the already-parsed `info` for the original image.
///
/// `info` and `original` are never mutated; the returned copy lives in
/// [`PreparedImage::bytes`].
pub(crate) fn prepare_with_info(
    original: &[u8],
    info: ImageInfo,
) -> Result<PreparedImage, LoaderError> {
    let mut bytes = original.to_vec();

    let fh = layout::file_header_offset(&bytes).ok_or(LoaderError::Patch("no file header"))?;
    let opt = layout::optional_header_offset(&bytes)
        .ok_or(LoaderError::Patch("no optional header"))?;

    let characteristics = info.characteristics | file_flags::DLL;
    let characteristics_at = field_offset(
        fh,
        layout::FILE_HEADER_CHARACTERISTICS,
        "file header characteristics offset overflow",
    )?;
    write_u16(&mut bytes, characteristics_at, characteristics)?;

    let entry_at = field_offset(
        opt,
        layout::OPT_ADDRESS_OF_ENTRY_POINT,
        "entry point offset overflow",
    )?;
    write_u32(&mut bytes, entry_at, 0)?;

    let checksum_at = field_offset(opt, layout::OPT_CHECKSUM, "checksum offset overflow")?;
    write_u32(&mut bytes, checksum_at, 0)?;

    let dll_characteristics_at = field_offset(
        opt,
        layout::OPT_DLL_CHARACTERISTICS,
        "DLL characteristics offset overflow",
    )?;
    let dll_characteristics = info.dll_characteristics & !dll_flags::FORCE_INTEGRITY;
    write_u16(&mut bytes, dll_characteristics_at, dll_characteristics)?;

    // Windows 10 assigns static TLS to the prepared DLL when its empty
    // import table is present. The parser has already walked one descriptor
    // per module up to the null terminator, regardless of the recorded Size.
    if let Some(at) = layout::data_directory_offset(&bytes, dir::IMPORT) {
        let rva = layout::read_u32(&bytes, at).ok_or(LoaderError::Patch("no import RVA"))?;
        if rva != 0 {
            let terminator = u32::try_from(info.imports.len())
                .ok()
                .and_then(|count| count.checked_mul(IMPORT_DESCRIPTOR_SIZE))
                .and_then(|offset| rva.checked_add(offset))
                .ok_or(LoaderError::Patch("import terminator RVA overflow"))?;
            write_u32(&mut bytes, at, terminator)?;
            let size_at = at
                .checked_add(4)
                .ok_or(LoaderError::Patch("import directory size offset overflow"))?;
            write_u32(&mut bytes, size_at, IMPORT_DESCRIPTOR_SIZE)?;
        }
    }
    if let Some(at) = layout::data_directory_offset(&bytes, dir::BOUND_IMPORT) {
        write(&mut bytes, at, &[0u8; layout::DATA_DIRECTORY_SIZE])?;
    }

    if let Some(tls) = info.tls.as_ref().filter(|tls| tls.callbacks_va != 0) {
        let at = rva_to_file_offset(&info, tls.directory_rva)
            .ok_or(LoaderError::Patch("TLS directory is not file-backed"))?;
        let callbacks_at = at
            .checked_add(layout::TLS64_ADDRESS_OF_CALLBACKS)
            .ok_or(LoaderError::Patch("TLS callbacks field offset overflow"))?;
        write_u64(&mut bytes, callbacks_at, 0)?;
        // The field's base relocation would turn the 0 into `delta`
        // whenever the loader maps the copy away from its preferred base,
        // and the loader then reads callbacks from there. Make that entry
        // a no-op.
        let field_rva = tls
            .directory_rva
            .checked_add(layout::TLS64_ADDRESS_OF_CALLBACKS as u32);
        if let Some(field_rva) = field_rva {
            for (entry, target) in dir64_relocations(&bytes, &info) {
                if target == field_rva {
                    write_u16(&mut bytes, entry, 0)?; // IMAGE_REL_BASED_ABSOLUTE
                }
            }
        }
    }

    Ok(PreparedImage {
        info,
        bytes,
        original_hash: fingerprint_128(original),
    })
}

/// Size of an IMAGE_IMPORT_DESCRIPTOR in the PE file.
const IMPORT_DESCRIPTOR_SIZE: u32 = 20;

/// Local section-backed RVA mapping, matching the upstream `larp-pe` rule.
fn rva_to_file_offset(info: &ImageInfo, rva: u32) -> Option<usize> {
    info.sections.iter().find_map(|section| {
        let delta = rva.checked_sub(section.rva)?;
        // Raw data may be padded past the virtual size; that padding is not
        // part of the section in memory.
        let backed = if section.virtual_size == 0 {
            section.file_size
        } else {
            section.virtual_size.min(section.file_size)
        };
        if delta >= backed {
            return None;
        }
        let offset = section.file_offset.checked_add(delta)?;
        usize::try_from(offset).ok()
    })
}

/// Every `IMAGE_REL_BASED_DIR64` base relocation: (file offset of its entry,
/// RVA it patches). Empty if the image has no readable relocation table.
fn dir64_relocations(bytes: &[u8], info: &ImageInfo) -> Vec<(usize, u32)> {
    const DIR64: u16 = 10;
    let mut out = Vec::new();
    let Some(d) = layout::data_directory_offset(bytes, dir::BASERELOC) else {
        return out;
    };
    let Some(size_at) = d.checked_add(4) else {
        return out;
    };
    let (Some(rva), Some(size)) = (
        layout::read_u32(bytes, d),
        layout::read_u32(bytes, size_at),
    ) else {
        return out;
    };
    if size == 0 {
        return out;
    }
    let Some(start) = rva_to_file_offset(info, rva) else {
        return out;
    };
    let Ok(size) = usize::try_from(size) else {
        return out;
    };
    let Some(end) = start.checked_add(size) else {
        return out;
    };
    let mut at = start;
    while at.checked_add(8).is_some_and(|next| next <= end) {
        let Some(header_at) = at.checked_add(4) else {
            break;
        };
        let (Some(page), Some(block)) = (
            layout::read_u32(bytes, at),
            layout::read_u32(bytes, header_at),
        ) else {
            break;
        };
        let block = block as usize;
        let Some(block_end) = at.checked_add(block) else {
            break;
        };
        if block < 8 || block_end > end {
            break;
        }
        let Some(mut entry) = at.checked_add(8) else {
            break;
        };
        while let Some(entry_end) = entry.checked_add(2) {
            if entry_end > block_end {
                break;
            }
            let Some(raw) = bytes.get(entry..entry_end) else {
                break;
            };
            let value = u16::from_le_bytes([raw[0], raw[1]]);
            // A sum past 4 GiB names nothing in an image.
            if value >> 12 == DIR64 {
                if let Some(target) = page.checked_add(u32::from(value & 0x0FFF)) {
                    out.push((entry, target));
                }
            }
            entry = entry_end;
        }
        at = block_end;
    }
    out
}

fn field_offset(base: usize, delta: usize, what: &'static str) -> Result<usize, LoaderError> {
    base.checked_add(delta).ok_or(LoaderError::Patch(what))
}

fn write_u16(bytes: &mut [u8], at: usize, value: u16) -> Result<(), LoaderError> {
    write(bytes, at, &value.to_le_bytes())
}

fn write_u32(bytes: &mut [u8], at: usize, value: u32) -> Result<(), LoaderError> {
    write(bytes, at, &value.to_le_bytes())
}

fn write_u64(bytes: &mut [u8], at: usize, value: u64) -> Result<(), LoaderError> {
    write(bytes, at, &value.to_le_bytes())
}

fn write(bytes: &mut [u8], at: usize, value: &[u8]) -> Result<(), LoaderError> {
    let end = at
        .checked_add(value.len())
        .ok_or(LoaderError::Patch("header field offset overflow"))?;
    let target = bytes
        .get_mut(at..end)
        .ok_or(LoaderError::Patch("header field outside of file"))?;
    target.copy_from_slice(value);
    Ok(())
}

const FNV_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
const FNV_SECOND_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

fn fnv1a(seed: u64, data: &[u8]) -> u64 {
    let mut hash = seed;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= data.len() as u64;
    hash = hash.wrapping_mul(FNV_PRIME);
    hash
}

/// Deterministic local 128-bit FNV-1a fingerprint (two different seeds).
fn fingerprint_128(data: &[u8]) -> [u8; 16] {
    let low = fnv1a(FNV_OFFSET_BASIS, data);
    let high = fnv1a(FNV_OFFSET_BASIS ^ FNV_SECOND_SEED, data);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&low.to_le_bytes());
    out[8..].copy_from_slice(&high.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::{ImportModule, ImportSymbol, SectionInfo, TlsInfo};

    const IMAGE_BASE: u64 = 0x1_4000_0000;
    const OPT: usize = 0x58;
    const TLS_RVA: u32 = 0x1000;
    const RELOC_VA: u32 = 0x2000;
    const DATA: usize = 0x600;

    fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        bytes[at..at + value.len()].copy_from_slice(value);
    }

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    /// Synthetic PE32+ image with TLS, import, bound-import and relocation
    /// directories plus a matching `ImageInfo`.
    fn synthetic_image() -> (Vec<u8>, ImageInfo) {
        let mut b = vec![0u8; 0x800];
        put(&mut b, 0, b"MZ");
        put(&mut b, 0x3C, &0x40u32.to_le_bytes());
        put(&mut b, 0x40, b"PE\0\0");
        // File header (0x44).
        put(&mut b, 0x44, &0x8664u16.to_le_bytes());
        put(&mut b, 0x46, &2u16.to_le_bytes());
        put(&mut b, 0x54, &0xF0u16.to_le_bytes());
        put(&mut b, 0x56, &0x0002u16.to_le_bytes());
        // Optional header (0x58).
        put(&mut b, OPT, &0x20Bu16.to_le_bytes());
        put(&mut b, OPT + 16, &0x1234u32.to_le_bytes());
        put(&mut b, OPT + 24, &IMAGE_BASE.to_le_bytes());
        put(&mut b, OPT + 32, &0x1000u32.to_le_bytes());
        put(&mut b, OPT + 36, &0x200u32.to_le_bytes());
        put(&mut b, OPT + 56, &0x4000u32.to_le_bytes());
        put(&mut b, OPT + 60, &0x400u32.to_le_bytes());
        put(&mut b, OPT + 64, &0xAABBCCDDu32.to_le_bytes());
        put(&mut b, OPT + 68, &3u16.to_le_bytes());
        put(&mut b, OPT + 70, &0x0180u16.to_le_bytes());
        put(&mut b, OPT + 108, &16u32.to_le_bytes());

        let reloc_entries = [0xA010u16, 0xA018, 0x3018, 0x0000];
        let reloc_size = 8 + 2 * reloc_entries.len() as u32;
        let mut directory = |index: usize, rva: u32, size: u32| {
            put(&mut b, OPT + 112 + 8 * index, &rva.to_le_bytes());
            put(&mut b, OPT + 116 + 8 * index, &size.to_le_bytes());
        };
        directory(dir::IMPORT, 0x1100, 20);
        directory(dir::BASERELOC, RELOC_VA, reloc_size);
        directory(dir::TLS, TLS_RVA, 40);
        directory(dir::BOUND_IMPORT, 0x11F0, 8);

        for (i, rva, file) in [(0u32, 0x1000u32, 0x400u32), (1, 0x2000, DATA as u32)] {
            let at = OPT + 0xF0 + 40 * i as usize;
            put(&mut b, at + 8, &0x200u32.to_le_bytes());
            put(&mut b, at + 12, &rva.to_le_bytes());
            put(&mut b, at + 16, &0x200u32.to_le_bytes());
            put(&mut b, at + 20, &file.to_le_bytes());
        }

        // TLS directory at RVA 0x1000 (file 0x400); callbacks pointer at +24.
        put(&mut b, 0x418, &(IMAGE_BASE + 0x2100).to_le_bytes());
        // Import descriptor + terminator at RVA 0x1100 (file 0x500).
        // TLS callback array at RVA 0x2100 (file 0x700).
        put(&mut b, 0x700, &0x1234u64.to_le_bytes());
        // Relocation block at RVA 0x2000 (file 0x600).
        put(&mut b, DATA, &0x1000u32.to_le_bytes());
        put(&mut b, DATA + 4, &reloc_size.to_le_bytes());
        for (i, entry) in reloc_entries.iter().enumerate() {
            put(&mut b, DATA + 8 + 2 * i, &entry.to_le_bytes());
        }

        let info = ImageInfo {
            machine: 0x8664,
            characteristics: 0x0002,
            timestamp: 0x1122_3344,
            subsystem: 3,
            dll_characteristics: 0x0180,
            image_base: IMAGE_BASE,
            size_of_image: 0x4000,
            entry_rva: 0x1234,
            stack_reserve: 0x10_0000,
            stack_commit: 0x1000,
            sections: vec![
                SectionInfo {
                    name: ".tls".to_owned(),
                    rva: 0x1000,
                    virtual_size: 0x200,
                    file_offset: 0x400,
                    file_size: 0x200,
                    characteristics: 0x4000_0040,
                },
                SectionInfo {
                    name: ".reloc".to_owned(),
                    rva: 0x2000,
                    virtual_size: 0x200,
                    file_offset: DATA as u32,
                    file_size: 0x200,
                    characteristics: 0x4200_0040,
                },
            ],
            imports: vec![ImportModule {
                dll: "kernel32.dll".to_owned(),
                entries: vec![crate::pe::ImportEntry {
                    symbol: ImportSymbol::Name {
                        hint: 0,
                        name: "ExitProcess".to_owned(),
                    },
                    iat_slot_rva: 0x1128,
                }],
            }],
            delay_imports: Vec::new(),
            exports: Vec::new(),
            tls: Some(TlsInfo {
                directory_rva: TLS_RVA,
                callbacks_va: IMAGE_BASE + 0x2100,
                callback_rvas: vec![0x1234],
            }),
            has_relocations: true,
            has_exception_table: false,
            has_load_config: false,
            codeview: None,
        };
        (b, info)
    }

    #[test]
    fn prepare_patches_headers_imports_tls_and_relocations_without_mutating_inputs() {
        let (original, info) = synthetic_image();
        let original_snapshot = original.clone();
        let info_characteristics = info.characteristics;
        let info_dll_characteristics = info.dll_characteristics;
        let info_callbacks = info.tls.as_ref().unwrap().callbacks_va;

        let prepared = prepare_with_info(&original, info.clone()).unwrap();

        // Inputs untouched.
        assert_eq!(original, original_snapshot);
        assert_eq!(info.characteristics, info_characteristics);
        assert_eq!(info.dll_characteristics, info_dll_characteristics);
        // Parsed info describes the original, not the patched copy.
        assert!(!prepared.info.is_dll());
        assert_eq!(prepared.info.characteristics, 0x0002);
        assert_eq!(prepared.info.dll_characteristics, 0x0180);
        assert_eq!(prepared.info.tls.as_ref().unwrap().callbacks_va, info_callbacks);

        // File header characteristics gained DLL.
        let fh = layout::file_header_offset(&prepared.bytes).unwrap();
        assert_eq!(
            u16_at(
                &prepared.bytes,
                fh + layout::FILE_HEADER_CHARACTERISTICS
            ),
            0x0002 | file_flags::DLL
        );

        let opt = layout::optional_header_offset(&prepared.bytes).unwrap();
        assert_eq!(
            layout::read_u32(&prepared.bytes, opt + layout::OPT_ADDRESS_OF_ENTRY_POINT),
            Some(0)
        );
        assert_eq!(
            layout::read_u32(&prepared.bytes, opt + layout::OPT_CHECKSUM),
            Some(0)
        );
        assert_eq!(
            u16_at(&prepared.bytes, opt + layout::OPT_DLL_CHARACTERISTICS),
            0x0100 // FORCE_INTEGRITY cleared, NX_COMPAT kept
        );

        // Import directory points at the 20-byte null terminator.
        let import_dir = layout::data_directory_offset(&prepared.bytes, dir::IMPORT).unwrap();
        assert_eq!(
            layout::read_u32(&prepared.bytes, import_dir),
            Some(0x1100 + 20)
        );
        assert_eq!(layout::read_u32(&prepared.bytes, import_dir + 4), Some(20));
        // Bound import directory cleared.
        let bound_dir = layout::data_directory_offset(&prepared.bytes, dir::BOUND_IMPORT).unwrap();
        assert_eq!(&prepared.bytes[bound_dir..bound_dir + 8], &[0u8; 8]);
        // TLS callbacks field zeroed; callback array untouched.
        assert_eq!(
            layout::read_u64(
                &prepared.bytes,
                0x400 + layout::TLS64_ADDRESS_OF_CALLBACKS
            ),
            Some(0)
        );
        assert_eq!(layout::read_u64(&prepared.bytes, 0x700), Some(0x1234));

        // Only the DIR64 entry targeting the TLS callbacks field is cleared.
        assert_eq!(u16_at(&prepared.bytes, DATA + 8), 0xA010);
        assert_eq!(u16_at(&prepared.bytes, DATA + 10), 0);
        assert_eq!(u16_at(&prepared.bytes, DATA + 12), 0x3018);
        assert_eq!(u16_at(&prepared.bytes, DATA + 14), 0);

        // Local fingerprint and naming.
        assert_eq!(prepared.original_hash.len(), 16);
        assert_eq!(prepared.hash_hex().len(), 32);
        assert!(prepared
            .hash_hex()
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(
            prepared.file_name(),
            format!("atole-image-{}.dll", prepared.hash_hex())
        );
    }

    #[test]
    fn prepare_rejects_malformed_headers_with_patch_error() {
        let err = prepare_with_info(&[0u8; 16], ImageInfo::default()).unwrap_err();
        assert!(matches!(err, LoaderError::Patch(_)), "{err}");
    }

    fn minimal_pe() -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[0..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        b[0x40..0x44].copy_from_slice(b"PE\0\0");
        // File header at 0x44.
        b[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        b[0x46..0x48].copy_from_slice(&1u16.to_le_bytes());
        b[0x54..0x56].copy_from_slice(&0xF0u16.to_le_bytes());
        b[0x56..0x58].copy_from_slice(&0x0002u16.to_le_bytes());
        // Optional header at 0x58.
        let opt = OPT;
        b[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        b[opt + 16..opt + 20].copy_from_slice(&0x1000u32.to_le_bytes());
        b[opt + 24..opt + 32].copy_from_slice(&IMAGE_BASE.to_le_bytes());
        b[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        b[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
        b[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        b[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
        b[opt + 64..opt + 68].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        b[opt + 68..opt + 70].copy_from_slice(&3u16.to_le_bytes());
        b[opt + 70..opt + 72].copy_from_slice(&0x0180u16.to_le_bytes());
        b[opt + 72..opt + 80].copy_from_slice(&0x10_0000u64.to_le_bytes());
        b[opt + 80..opt + 88].copy_from_slice(&0x1000u64.to_le_bytes());
        b[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        // Section header at opt + 0xF0.
        let sh = opt + 0xF0;
        b[sh..sh + 5].copy_from_slice(b".text");
        b[sh + 8..sh + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        b[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        b[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes());
        b[sh + 20..sh + 24].copy_from_slice(&0x200u32.to_le_bytes());
        b[sh + 36..sh + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
        b
    }

    #[test]
    fn prepare_parses_and_patches_minimal_pe() {
        let original = minimal_pe();
        let snapshot = original.clone();
        let prepared = prepare(&original).expect("PE parser must be available");
        assert_eq!(original, snapshot);
        assert!(!prepared.info.is_dll());
        let fh = layout::file_header_offset(&prepared.bytes).unwrap();
        assert_eq!(
            u16_at(&prepared.bytes, fh + layout::FILE_HEADER_CHARACTERISTICS),
            0x0002 | file_flags::DLL
        );
        let opt = layout::optional_header_offset(&prepared.bytes).unwrap();
        assert_eq!(
            layout::read_u32(&prepared.bytes, opt + layout::OPT_ADDRESS_OF_ENTRY_POINT),
            Some(0)
        );
        assert_eq!(
            layout::read_u32(&prepared.bytes, opt + layout::OPT_CHECKSUM),
            Some(0)
        );
        assert_eq!(
            u16_at(&prepared.bytes, opt + layout::OPT_DLL_CHARACTERISTICS),
            0x0100
        );
        assert_eq!(prepared.hash_hex().len(), 32);
    }
}

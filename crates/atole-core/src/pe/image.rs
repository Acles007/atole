//! Read-only PE32+ image information, extracted in one pass without external
//! crates. Every offset and count is checked against the input bytes so
//! malformed images return [`PeError`] instead of panicking.

use crate::pe::layout::{self, dir};
use crate::pe::{PeError, MACHINE_AMD64};

/// Everything the runtime needs to know about a PE32+ image.
#[derive(Debug, Clone, Default)]
pub struct ImageInfo {
    pub machine: u16,
    /// `IMAGE_FILE_HEADER::Characteristics`.
    pub characteristics: u16,
    pub timestamp: u32,
    pub subsystem: u16,
    /// `IMAGE_OPTIONAL_HEADER64::DllCharacteristics`.
    pub dll_characteristics: u16,
    pub image_base: u64,
    pub size_of_image: u32,
    pub entry_rva: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub sections: Vec<SectionInfo>,
    pub imports: Vec<ImportModule>,
    pub delay_imports: Vec<ImportModule>,
    pub exports: Vec<ExportInfo>,
    pub tls: Option<TlsInfo>,
    pub has_relocations: bool,
    pub has_exception_table: bool,
    pub has_load_config: bool,
    pub codeview: Option<CodeViewInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct SectionInfo {
    pub name: String,
    pub rva: u32,
    pub virtual_size: u32,
    pub file_offset: u32,
    pub file_size: u32,
    pub characteristics: u32,
}

/// One imported DLL and the symbols taken from it.
#[derive(Debug, Clone, Default)]
pub struct ImportModule {
    /// DLL name exactly as written in the image (case preserved).
    pub dll: String,
    pub entries: Vec<ImportEntry>,
}

#[derive(Debug, Clone)]
pub struct ImportEntry {
    pub symbol: ImportSymbol,
    /// RVA of the 8-byte IAT slot the loader must fill in.
    pub iat_slot_rva: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImportSymbol {
    Name { hint: u16, name: String },
    Ordinal(u16),
}

impl std::fmt::Display for ImportSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportSymbol::Name { name, .. } => f.write_str(name),
            ImportSymbol::Ordinal(o) => write!(f, "#{o}"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExportInfo {
    pub name: Option<String>,
    pub ordinal: u16,
    /// `None` for forwarded exports.
    pub rva: Option<u32>,
    /// `"dll.name"` or `"dll.#ordinal"` for forwarded exports.
    pub forward: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TlsInfo {
    /// RVA of `IMAGE_TLS_DIRECTORY64`.
    pub directory_rva: u32,
    /// VA (at the preferred base) of the callback array, 0 if none.
    pub callbacks_va: u64,
    /// Callback RVAs, in call order.
    pub callback_rvas: Vec<u32>,
}

/// CodeView (RSDS) record: identifies the exact build that produced an image.
#[derive(Debug, Clone, Default)]
pub struct CodeViewInfo {
    pub pdb_path: String,
    pub guid: [u8; 16],
    pub age: u32,
}

impl CodeViewInfo {
    /// The key symbol servers use: GUID (Windows byte order) + age.
    pub fn symbol_key(&self) -> String {
        let g = &self.guid;
        let d1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
        let d2 = u16::from_le_bytes([g[4], g[5]]);
        let d3 = u16::from_le_bytes([g[6], g[7]]);
        let mut s = format!("{d1:08X}{d2:04X}{d3:04X}");
        for b in &g[8..] {
            s.push_str(&format!("{b:02X}"));
        }
        s.push_str(&format!("{:X}", self.age));
        s
    }
}

const PE32_MAGIC: u16 = 0x10B;
const PE32_PLUS_MAGIC: u16 = 0x20B;
const MAX_DATA_DIRECTORIES: u32 = 16;
const MAX_IMPORT_DESCRIPTORS: usize = 4096;
const MAX_IMPORT_THUNKS: usize = 1 << 20;
const MAX_TLS_CALLBACKS: usize = 1024;
const SECTION_HEADER_SIZE: usize = 40;
const IMPORT_DESCRIPTOR_SIZE: usize = 20;
const DELAY_IMPORT_DESCRIPTOR_SIZE: usize = 32;
const THUNK_SIZE: usize = 8;
const EXPORT_DIRECTORY_SIZE: usize = 40;
const DEBUG_DIRECTORY_SIZE: usize = 28;
const IMAGE_DEBUG_TYPE_CODEVIEW: u32 = 2;
const IMAGE_ORDINAL_FLAG64: u64 = 1 << 63;

mod fh {
    pub const MACHINE: usize = 0;
    pub const NUMBER_OF_SECTIONS: usize = 2;
    pub const TIMESTAMP: usize = 4;
    pub const SIZE_OF_OPTIONAL_HEADER: usize = 16;
    pub const CHARACTERISTICS: usize = 18;
}

mod opt {
    pub const MAGIC: usize = 0;
    pub const IMAGE_BASE: usize = 24;
    pub const SIZE_OF_IMAGE: usize = 56;
    pub const SUBSYSTEM: usize = 68;
    pub const STACK_RESERVE: usize = 72;
    pub const STACK_COMMIT: usize = 80;
}

mod section_header {
    pub const NAME: usize = 0;
    pub const NAME_LEN: usize = 8;
    pub const VIRTUAL_SIZE: usize = 8;
    pub const VIRTUAL_ADDRESS: usize = 12;
    pub const SIZE_OF_RAW_DATA: usize = 16;
    pub const POINTER_TO_RAW_DATA: usize = 20;
    pub const CHARACTERISTICS: usize = 36;
}

fn malformed(message: impl Into<String>) -> PeError {
    PeError::Malformed(message.into())
}

fn read_u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    let raw: [u8; 2] = bytes.get(at..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(raw))
}

fn backed_len(section: &SectionInfo) -> u32 {
    if section.virtual_size == 0 {
        section.file_size
    } else {
        section.virtual_size.min(section.file_size)
    }
}

impl ImageInfo {
    /// Parses a complete PE32+ x86-64 image from its file bytes.
    pub fn parse(data: &[u8]) -> Result<Self, PeError> {
        if data.get(0..2) != Some(&b"MZ"[..]) {
            return Err(malformed("missing MZ signature"));
        }
        let lfanew = layout::read_u32(data, layout::DOS_E_LFANEW)
            .ok_or_else(|| malformed("truncated DOS header"))? as usize;
        let signature_end = lfanew
            .checked_add(layout::NT_SIGNATURE_SIZE)
            .ok_or_else(|| malformed("e_lfanew overflows the address space"))?;
        if data.get(lfanew..signature_end) != Some(&b"PE\0\0"[..]) {
            return Err(malformed("missing PE signature"));
        }

        let file_header_off = signature_end;
        let file_header_end = file_header_off
            .checked_add(layout::FILE_HEADER_SIZE)
            .ok_or_else(|| malformed("file header offset overflow"))?;
        let fh = data
            .get(file_header_off..file_header_end)
            .ok_or_else(|| malformed("truncated file header"))?;
        let machine = read_u16_at(fh, fh::MACHINE)
            .ok_or_else(|| malformed("truncated file header machine"))?;
        if machine != MACHINE_AMD64 {
            return Err(PeError::Unsupported(format!(
                "machine 0x{machine:04x} is not AMD64"
            )));
        }
        let number_of_sections = read_u16_at(fh, fh::NUMBER_OF_SECTIONS)
            .ok_or_else(|| malformed("truncated file header section count"))?;
        let timestamp = layout::read_u32(fh, fh::TIMESTAMP)
            .ok_or_else(|| malformed("truncated file header timestamp"))?;
        let optional_size = usize::from(
            read_u16_at(fh, fh::SIZE_OF_OPTIONAL_HEADER)
                .ok_or_else(|| malformed("truncated file header optional header size"))?,
        );
        let characteristics = read_u16_at(fh, fh::CHARACTERISTICS)
            .ok_or_else(|| malformed("truncated file header characteristics"))?;

        let opt_off = file_header_end;
        let opt_end = opt_off
            .checked_add(optional_size)
            .ok_or_else(|| malformed("optional header size overflow"))?;
        let opt = data
            .get(opt_off..opt_end)
            .ok_or_else(|| malformed("optional header outside of file"))?;
        if optional_size < layout::OPT_DATA_DIRECTORY {
            return Err(malformed("optional header is too small for PE32+"));
        }
        let magic = read_u16_at(opt, opt::MAGIC)
            .ok_or_else(|| malformed("truncated optional header magic"))?;
        match magic {
            PE32_PLUS_MAGIC => {}
            PE32_MAGIC => {
                return Err(PeError::Unsupported(
                    "expected PE32+ (magic 0x20b), found PE32 (magic 0x10b)".to_owned(),
                ));
            }
            other => {
                return Err(PeError::Unsupported(format!(
                    "expected PE32+ (magic 0x20b), found 0x{other:04x}"
                )));
            }
        }

        let directory_count = layout::read_u32(opt, layout::OPT_NUMBER_OF_RVA_AND_SIZES)
            .ok_or_else(|| malformed("truncated data directory count"))?;
        if directory_count > MAX_DATA_DIRECTORIES {
            return Err(malformed(format!(
                "data directory count {directory_count} exceeds {MAX_DATA_DIRECTORIES}"
            )));
        }
        let directory_count_usize = usize::try_from(directory_count)
            .map_err(|_| malformed("data directory count overflow"))?;
        let directories_bytes = directory_count_usize
            .checked_mul(layout::DATA_DIRECTORY_SIZE)
            .ok_or_else(|| malformed("data directory table size overflow"))?;
        let directories_end = layout::OPT_DATA_DIRECTORY
            .checked_add(directories_bytes)
            .ok_or_else(|| malformed("data directory table offset overflow"))?;
        if directories_end > optional_size {
            return Err(malformed(
                "optional header is too small for the declared data directories",
            ));
        }

        let entry_rva = layout::read_u32(opt, layout::OPT_ADDRESS_OF_ENTRY_POINT)
            .ok_or_else(|| malformed("truncated optional header entry point"))?;
        let image_base = layout::read_u64(opt, opt::IMAGE_BASE)
            .ok_or_else(|| malformed("truncated optional header image base"))?;
        let size_of_image = layout::read_u32(opt, opt::SIZE_OF_IMAGE)
            .ok_or_else(|| malformed("truncated optional header image size"))?;
        let subsystem = read_u16_at(opt, opt::SUBSYSTEM)
            .ok_or_else(|| malformed("truncated optional header subsystem"))?;
        let dll_characteristics = read_u16_at(opt, layout::OPT_DLL_CHARACTERISTICS)
            .ok_or_else(|| malformed("truncated optional header DLL characteristics"))?;
        let stack_reserve = layout::read_u64(opt, opt::STACK_RESERVE)
            .ok_or_else(|| malformed("truncated optional header stack reserve"))?;
        let stack_commit = layout::read_u64(opt, opt::STACK_COMMIT)
            .ok_or_else(|| malformed("truncated optional header stack commit"))?;

        let mut directories = Vec::with_capacity(directory_count_usize);
        for index in 0..directory_count_usize {
            let at = index
                .checked_mul(layout::DATA_DIRECTORY_SIZE)
                .and_then(|offset| offset.checked_add(layout::OPT_DATA_DIRECTORY))
                .ok_or_else(|| malformed("data directory entry offset overflow"))?;
            let rva = layout::read_u32(opt, at)
                .ok_or_else(|| malformed("truncated data directory entry"))?;
            let size_at = at
                .checked_add(4)
                .ok_or_else(|| malformed("data directory entry offset overflow"))?;
            let size = layout::read_u32(opt, size_at)
                .ok_or_else(|| malformed("truncated data directory entry"))?;
            directories.push((rva, size));
        }

        let sections_off = opt_off
            .checked_add(optional_size)
            .ok_or_else(|| malformed("section table offset overflow"))?;
        let section_count = usize::from(number_of_sections);
        let table_bytes = section_count
            .checked_mul(SECTION_HEADER_SIZE)
            .ok_or_else(|| malformed("section table size overflow"))?;
        let table_end = sections_off
            .checked_add(table_bytes)
            .ok_or_else(|| malformed("section table end overflow"))?;
        let table = data
            .get(sections_off..table_end)
            .ok_or_else(|| malformed("section table extends outside of file"))?;
        let mut sections = Vec::with_capacity(section_count);
        for raw in table.as_chunks::<SECTION_HEADER_SIZE>().0 {
            let raw: &[u8] = raw;
            let name_bytes = raw
                .get(section_header::NAME..section_header::NAME + section_header::NAME_LEN)
                .ok_or_else(|| malformed("truncated section header name"))?;
            let name_len = name_bytes
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(name_bytes.len());
            let name = String::from_utf8_lossy(name_bytes.get(..name_len).unwrap_or(name_bytes))
                .into_owned();
            let virtual_size = layout::read_u32(raw, section_header::VIRTUAL_SIZE)
                .ok_or_else(|| malformed("truncated section header virtual size"))?;
            let rva = layout::read_u32(raw, section_header::VIRTUAL_ADDRESS)
                .ok_or_else(|| malformed("truncated section header virtual address"))?;
            let file_size = layout::read_u32(raw, section_header::SIZE_OF_RAW_DATA)
                .ok_or_else(|| malformed("truncated section header raw size"))?;
            let file_offset = layout::read_u32(raw, section_header::POINTER_TO_RAW_DATA)
                .ok_or_else(|| malformed("truncated section header raw pointer"))?;
            let section_characteristics = layout::read_u32(raw, section_header::CHARACTERISTICS)
                .ok_or_else(|| malformed("truncated section header characteristics"))?;
            if file_size != 0 {
                let raw_end = file_offset
                    .checked_add(file_size)
                    .ok_or_else(|| malformed(format!("section {name} raw range overflow")))?;
                let raw_end = usize::try_from(raw_end)
                    .map_err(|_| malformed(format!("section {name} raw range overflow")))?;
                if raw_end > data.len() {
                    return Err(malformed(format!(
                        "section {name} raw data extends outside of file"
                    )));
                }
            }
            sections.push(SectionInfo {
                name,
                rva,
                virtual_size,
                file_offset,
                file_size,
                characteristics: section_characteristics,
            });
        }

        let mut info = ImageInfo {
            machine,
            characteristics,
            timestamp,
            subsystem,
            dll_characteristics,
            image_base,
            size_of_image,
            entry_rva,
            stack_reserve,
            stack_commit,
            sections,
            imports: Vec::new(),
            delay_imports: Vec::new(),
            exports: Vec::new(),
            tls: None,
            has_relocations: dir_present(&directories, dir::BASERELOC)
                && (characteristics & layout::file_flags::RELOCS_STRIPPED) == 0,
            has_exception_table: dir_present(&directories, dir::EXCEPTION),
            has_load_config: dir_present(&directories, dir::LOAD_CONFIG),
            codeview: None,
        };
        info.imports = parse_imports(&info, data, &directories)?;
        info.delay_imports = parse_delay_imports(&info, data, &directories)?;
        info.exports = parse_exports(&info, data, &directories)?;
        info.tls = parse_tls(&info, data, &directories)?;
        info.codeview = parse_codeview(&info, data, &directories)?;
        Ok(info)
    }

    pub fn is_dll(&self) -> bool {
        (self.characteristics & layout::file_flags::DLL) != 0
    }

    /// Maps an RVA to an offset in the file, if it is backed by file data.
    pub fn rva_to_file_offset(&self, rva: u32) -> Option<u32> {
        self.sections.iter().find_map(|section| {
            let delta = rva.checked_sub(section.rva)?;
            if delta >= backed_len(section) {
                return None;
            }
            section.file_offset.checked_add(delta)
        })
    }

    /// Returns the section whose file-backed range contains `rva`.
    pub fn section_for_rva(&self, rva: u32) -> Option<&SectionInfo> {
        self.sections.iter().find(|section| {
            rva.checked_sub(section.rva)
                .is_some_and(|delta| delta < backed_len(section))
        })
    }

    /// Number of imported symbols across normal and delay imports.
    pub fn import_count(&self) -> usize {
        self.imports
            .iter()
            .chain(&self.delay_imports)
            .map(|module| module.entries.len())
            .sum()
    }

    pub fn subsystem_name(&self) -> &'static str {
        use layout::subsystem::*;
        match self.subsystem {
            WINDOWS_GUI => "windows-gui",
            WINDOWS_CUI => "windows-cui",
            XBOX => "xbox",
            XBOX_CODE_CATALOG => "xbox-code-catalog",
            _ => "other",
        }
    }

    /// File-backed bytes from `rva` to the end of its section.
    fn data_at<'d>(&self, data: &'d [u8], rva: u32) -> Option<&'d [u8]> {
        let section = self.section_for_rva(rva)?;
        let delta = usize::try_from(rva.checked_sub(section.rva)?).ok()?;
        let backed = usize::try_from(backed_len(section)).ok()?;
        let start = usize::try_from(section.file_offset).ok()?;
        let end = start.checked_add(backed)?;
        let section_bytes = data.get(start..end)?;
        section_bytes.get(delta..)
    }
}

fn dir_present(directories: &[(u32, u32)], index: usize) -> bool {
    directories
        .get(index)
        .is_some_and(|&(rva, size)| rva != 0 && size != 0)
}

fn directory(directories: &[(u32, u32)], index: usize) -> Option<(u32, u32)> {
    directories.get(index).copied().filter(|&(rva, _)| rva != 0)
}

fn rva_exact<'d>(info: &ImageInfo, data: &'d [u8], rva: u32, len: usize) -> Option<&'d [u8]> {
    info.data_at(data, rva)?.get(..len)
}

fn read_u16_rva(info: &ImageInfo, data: &[u8], rva: u32) -> Option<u16> {
    let bytes = rva_exact(info, data, rva, 2)?;
    read_u16_at(bytes, 0)
}

fn read_cstr(info: &ImageInfo, data: &[u8], rva: u32) -> Option<String> {
    let bytes = info.data_at(data, rva)?;
    let end = bytes.iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(bytes.get(..end)?).into_owned())
}

fn rva_array<'d>(
    info: &ImageInfo,
    data: &'d [u8],
    rva: u32,
    count: usize,
    element_size: usize,
    what: &str,
) -> Result<&'d [u8], PeError> {
    let len = count
        .checked_mul(element_size)
        .ok_or_else(|| malformed(format!("{what} size overflow")))?;
    if len == 0 {
        return Ok(&[]);
    }
    let bytes = info
        .data_at(data, rva)
        .ok_or_else(|| malformed(format!("{what} at {rva:#x} is outside of sections")))?;
    bytes
        .get(..len)
        .ok_or_else(|| malformed(format!("{what} at {rva:#x} is truncated")))
}

fn table_u32(table: &[u8], index: usize) -> Option<u32> {
    let at = index.checked_mul(4)?;
    layout::read_u32(table, at)
}

fn table_u16(table: &[u8], index: usize) -> Option<u16> {
    let at = index.checked_mul(2)?;
    read_u16_at(table, at)
}

fn parse_imports(
    info: &ImageInfo,
    data: &[u8],
    directories: &[(u32, u32)],
) -> Result<Vec<ImportModule>, PeError> {
    let Some((import_rva, _)) = directory(directories, dir::IMPORT) else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    let mut index: u32 = 0;
    loop {
        if modules.len() >= MAX_IMPORT_DESCRIPTORS {
            return Err(malformed(format!(
                "import descriptor table at {import_rva:#x} is not terminated"
            )));
        }
        let delta = index
            .checked_mul(IMPORT_DESCRIPTOR_SIZE as u32)
            .ok_or_else(|| malformed("import descriptor offset overflow"))?;
        let rva = import_rva
            .checked_add(delta)
            .ok_or_else(|| malformed("import descriptor table RVA overflow"))?;
        let descriptor = rva_exact(info, data, rva, IMPORT_DESCRIPTOR_SIZE).ok_or_else(|| {
            malformed(format!(
                "import descriptor at {rva:#x} is outside of sections"
            ))
        })?;
        let original_first_thunk = layout::read_u32(descriptor, 0)
            .ok_or_else(|| malformed("truncated import descriptor"))?;
        let timestamp = layout::read_u32(descriptor, 4)
            .ok_or_else(|| malformed("truncated import descriptor"))?;
        let forwarder_chain = layout::read_u32(descriptor, 8)
            .ok_or_else(|| malformed("truncated import descriptor"))?;
        let name_rva = layout::read_u32(descriptor, 12)
            .ok_or_else(|| malformed("truncated import descriptor"))?;
        let first_thunk = layout::read_u32(descriptor, 16)
            .ok_or_else(|| malformed("truncated import descriptor"))?;
        if original_first_thunk == 0
            && timestamp == 0
            && forwarder_chain == 0
            && name_rva == 0
            && first_thunk == 0
        {
            break;
        }
        if name_rva == 0 {
            return Err(malformed(format!(
                "import descriptor at {rva:#x} has no DLL name"
            )));
        }
        let dll = read_cstr(info, data, name_rva).ok_or_else(|| {
            malformed(format!(
                "import DLL name at {name_rva:#x} is outside of sections or unterminated"
            ))
        })?;
        if first_thunk == 0 {
            return Err(malformed(format!("import descriptor for {dll} has no IAT")));
        }
        let lookup_rva = if original_first_thunk != 0 {
            original_first_thunk
        } else {
            first_thunk
        };
        let entries = parse_thunks(info, data, lookup_rva, first_thunk, "import")?;
        modules.push(ImportModule { dll, entries });
        index = index
            .checked_add(1)
            .ok_or_else(|| malformed("import descriptor index overflow"))?;
    }
    Ok(modules)
}

fn parse_delay_imports(
    info: &ImageInfo,
    data: &[u8],
    directories: &[(u32, u32)],
) -> Result<Vec<ImportModule>, PeError> {
    let Some((delay_rva, _)) = directory(directories, dir::DELAY_IMPORT) else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    let mut index: u32 = 0;
    loop {
        if modules.len() >= MAX_IMPORT_DESCRIPTORS {
            return Err(malformed(format!(
                "delay import descriptor table at {delay_rva:#x} is not terminated"
            )));
        }
        let delta = index
            .checked_mul(DELAY_IMPORT_DESCRIPTOR_SIZE as u32)
            .ok_or_else(|| malformed("delay import descriptor offset overflow"))?;
        let rva = delay_rva
            .checked_add(delta)
            .ok_or_else(|| malformed("delay import descriptor table RVA overflow"))?;
        let descriptor =
            rva_exact(info, data, rva, DELAY_IMPORT_DESCRIPTOR_SIZE).ok_or_else(|| {
                malformed(format!(
                    "delay import descriptor at {rva:#x} is outside of sections"
                ))
            })?;
        let mut fields = [0u32; 8];
        for (slot, field) in fields.iter_mut().enumerate() {
            let at = slot
                .checked_mul(4)
                .ok_or_else(|| malformed("delay import field offset overflow"))?;
            *field = layout::read_u32(descriptor, at)
                .ok_or_else(|| malformed("truncated delay import descriptor"))?;
        }
        if fields.iter().all(|&field| field == 0) {
            break;
        }
        let rva_based = (fields[0] & 1) != 0;
        let dll_name_rva = delay_rva_field(fields[1], rva_based, info.image_base);
        let iat_rva = delay_rva_field(fields[3], rva_based, info.image_base);
        let name_table_rva = delay_rva_field(fields[4], rva_based, info.image_base);
        if dll_name_rva == 0 {
            return Err(malformed(format!(
                "delay import descriptor at {rva:#x} has no DLL name"
            )));
        }
        let dll = read_cstr(info, data, dll_name_rva).ok_or_else(|| {
            malformed(format!(
                "delay import DLL name at {dll_name_rva:#x} is outside of sections or unterminated"
            ))
        })?;
        if iat_rva == 0 || name_table_rva == 0 {
            return Err(malformed(format!(
                "delay import descriptor for {dll} has no IAT or name table"
            )));
        }
        let entries = parse_thunks(info, data, name_table_rva, iat_rva, "delay import")?;
        modules.push(ImportModule { dll, entries });
        index = index
            .checked_add(1)
            .ok_or_else(|| malformed("delay import descriptor index overflow"))?;
    }
    Ok(modules)
}

/// Delay-load descriptors normally carry RVAs (`Attributes & 1`), but old
/// linkers emitted VAs; convert those when they clearly look like VAs, and
/// otherwise keep the RVA-style value.
fn delay_rva_field(value: u32, rva_based: bool, image_base: u64) -> u32 {
    if value == 0 || rva_based {
        return value;
    }
    let va = u64::from(value);
    if va < image_base {
        return value;
    }
    match va
        .checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
    {
        Some(rva) => rva,
        None => value,
    }
}

fn parse_thunks(
    info: &ImageInfo,
    data: &[u8],
    lookup_rva: u32,
    iat_rva: u32,
    kind: &str,
) -> Result<Vec<ImportEntry>, PeError> {
    let mut entries = Vec::new();
    let mut index: u32 = 0;
    loop {
        if entries.len() >= MAX_IMPORT_THUNKS {
            return Err(malformed(format!(
                "{kind} lookup table at {lookup_rva:#x} is not terminated"
            )));
        }
        let offset = index.checked_mul(THUNK_SIZE as u32).ok_or_else(|| {
            malformed(format!("{kind} lookup table at {lookup_rva:#x} overflows"))
        })?;
        let thunk_rva = lookup_rva.checked_add(offset).ok_or_else(|| {
            malformed(format!("{kind} lookup table at {lookup_rva:#x} overflows"))
        })?;
        let thunk_bytes = rva_exact(info, data, thunk_rva, THUNK_SIZE).ok_or_else(|| {
            malformed(format!(
                "{kind} lookup table at {lookup_rva:#x} runs outside of sections"
            ))
        })?;
        let thunk = layout::read_u64(thunk_bytes, 0)
            .ok_or_else(|| malformed(format!("truncated {kind} thunk")))?;
        if thunk == 0 {
            break;
        }
        let iat_slot_rva = iat_rva
            .checked_add(offset)
            .filter(|&slot| {
                slot.checked_add(THUNK_SIZE as u32)
                    .is_some_and(|end| end <= info.size_of_image)
            })
            .ok_or_else(|| malformed(format!("IAT at {iat_rva:#x} runs outside the image")))?;
        let symbol = if (thunk & IMAGE_ORDINAL_FLAG64) != 0 {
            ImportSymbol::Ordinal((thunk & 0xFFFF) as u16)
        } else {
            let name_rva = u32::try_from(thunk).map_err(|_| {
                malformed(format!("{kind} name RVA 0x{thunk:x} is outside the image"))
            })?;
            let hint = read_u16_rva(info, data, name_rva).ok_or_else(|| {
                malformed(format!(
                    "{kind} name at {name_rva:#x} is outside of sections"
                ))
            })?;
            let name_at = name_rva
                .checked_add(2)
                .ok_or_else(|| malformed(format!("{kind} name at {name_rva:#x} overflows")))?;
            let name = read_cstr(info, data, name_at).ok_or_else(|| {
                malformed(format!(
                    "{kind} name at {name_rva:#x} is outside of sections or unterminated"
                ))
            })?;
            ImportSymbol::Name { hint, name }
        };
        entries.push(ImportEntry {
            symbol,
            iat_slot_rva,
        });
        index = index
            .checked_add(1)
            .ok_or_else(|| malformed(format!("{kind} thunk index overflow")))?;
    }
    Ok(entries)
}

fn parse_exports(
    info: &ImageInfo,
    data: &[u8],
    directories: &[(u32, u32)],
) -> Result<Vec<ExportInfo>, PeError> {
    let Some((export_rva, export_size)) = directory(directories, dir::EXPORT) else {
        return Ok(Vec::new());
    };
    let export_directory =
        rva_exact(info, data, export_rva, EXPORT_DIRECTORY_SIZE).ok_or_else(|| {
            malformed(format!(
                "export directory at {export_rva:#x} is outside of sections"
            ))
        })?;
    let _dll_name_rva = layout::read_u32(export_directory, 12)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let base = layout::read_u32(export_directory, 16)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let number_of_functions = layout::read_u32(export_directory, 20)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let number_of_names = layout::read_u32(export_directory, 24)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let address_of_functions = layout::read_u32(export_directory, 28)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let address_of_names = layout::read_u32(export_directory, 32)
        .ok_or_else(|| malformed("truncated export directory"))?;
    let address_of_name_ordinals = layout::read_u32(export_directory, 36)
        .ok_or_else(|| malformed("truncated export directory"))?;

    let function_count = usize::try_from(number_of_functions)
        .map_err(|_| malformed("export function count overflow"))?;
    let name_count =
        usize::try_from(number_of_names).map_err(|_| malformed("export name count overflow"))?;
    let functions = rva_array(
        info,
        data,
        address_of_functions,
        function_count,
        4,
        "export function table",
    )?;
    let names = rva_array(
        info,
        data,
        address_of_names,
        name_count,
        4,
        "export name table",
    )?;
    let ordinals = rva_array(
        info,
        data,
        address_of_name_ordinals,
        name_count,
        2,
        "export ordinal table",
    )?;

    let mut function_names: Vec<Option<String>> = vec![None; function_count];
    for index in 0..name_count {
        let name_rva =
            table_u32(names, index).ok_or_else(|| malformed("truncated export name table"))?;
        let function_index = usize::from(
            table_u16(ordinals, index)
                .ok_or_else(|| malformed("truncated export ordinal table"))?,
        );
        if function_index >= function_count {
            return Err(malformed(format!(
                "export name {index} references ordinal index {function_index} outside the function table"
            )));
        }
        if name_rva == 0 {
            return Err(malformed(format!("export name {index} has no name RVA")));
        }
        let name = read_cstr(info, data, name_rva).ok_or_else(|| {
            malformed(format!(
                "export name at {name_rva:#x} is outside of sections or unterminated"
            ))
        })?;
        let slot = function_names
            .get_mut(function_index)
            .ok_or_else(|| malformed("export ordinal index outside the function table"))?;
        if slot.is_none() {
            *slot = Some(name);
        }
    }

    let export_range_end = if export_size == 0 {
        None
    } else {
        export_rva.checked_add(export_size)
    };
    let mut exports = Vec::new();
    for index in 0..function_count {
        let function_rva = table_u32(functions, index)
            .ok_or_else(|| malformed("truncated export function table"))?;
        if function_rva == 0 {
            continue;
        }
        let index_u32 =
            u32::try_from(index).map_err(|_| malformed("export function index overflow"))?;
        let ordinal_value = base
            .checked_add(index_u32)
            .ok_or_else(|| malformed("export ordinal overflow"))?;
        let ordinal = u16::try_from(ordinal_value)
            .map_err(|_| malformed(format!("export ordinal {ordinal_value} exceeds 16 bits")))?;
        let is_forward =
            export_range_end.is_some_and(|end| function_rva >= export_rva && function_rva < end);
        let (rva, forward) = if is_forward {
            let text = read_cstr(info, data, function_rva).ok_or_else(|| {
                malformed(format!(
                    "export forwarder at {function_rva:#x} is outside of sections or unterminated"
                ))
            })?;
            (None, Some(parse_forwarder(&text)?))
        } else {
            (Some(function_rva), None)
        };
        let name = function_names.get_mut(index).and_then(|slot| slot.take());
        exports.push(ExportInfo {
            name,
            ordinal,
            rva,
            forward,
        });
    }
    Ok(exports)
}

fn parse_forwarder(text: &str) -> Result<String, PeError> {
    let (dll, rest) = text
        .split_once('.')
        .ok_or_else(|| malformed(format!("invalid export forwarder {text:?}")))?;
    if dll.is_empty() || rest.is_empty() {
        return Err(malformed(format!("invalid export forwarder {text:?}")));
    }
    if let Some(ordinal_text) = rest.strip_prefix('#') {
        let ordinal = ordinal_text
            .parse::<u16>()
            .map_err(|_| malformed(format!("invalid export forwarder ordinal in {text:?}")))?;
        return Ok(format!("{dll}.#{ordinal}"));
    }
    Ok(format!("{dll}.{rest}"))
}

fn parse_tls(
    info: &ImageInfo,
    data: &[u8],
    directories: &[(u32, u32)],
) -> Result<Option<TlsInfo>, PeError> {
    let Some((directory_rva, _)) = directory(directories, dir::TLS) else {
        return Ok(None);
    };
    let directory = info
        .data_at(data, directory_rva)
        .ok_or_else(|| malformed("TLS directory outside of sections"))?;
    let callbacks_va = layout::read_u64(directory, layout::TLS64_ADDRESS_OF_CALLBACKS)
        .ok_or_else(|| malformed("truncated TLS directory"))?;
    let mut callback_rvas = Vec::new();
    if callbacks_va != 0 {
        let array_rva = va_to_rva(callbacks_va, info.image_base)?;
        let array = info
            .data_at(data, array_rva)
            .ok_or_else(|| malformed("TLS callback array outside of sections"))?;
        for slot in array.as_chunks::<8>().0.iter().take(MAX_TLS_CALLBACKS) {
            let va = u64::from_le_bytes(*slot);
            if va == 0 {
                break;
            }
            callback_rvas.push(va_to_rva(va, info.image_base)?);
        }
    }
    Ok(Some(TlsInfo {
        directory_rva,
        callbacks_va,
        callback_rvas,
    }))
}

fn va_to_rva(va: u64, image_base: u64) -> Result<u32, PeError> {
    va.checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
        .ok_or_else(|| malformed(format!("VA 0x{va:x} is outside the image")))
}

fn parse_codeview(
    info: &ImageInfo,
    data: &[u8],
    directories: &[(u32, u32)],
) -> Result<Option<CodeViewInfo>, PeError> {
    let Some((debug_rva, debug_size)) = directory(directories, dir::DEBUG) else {
        return Ok(None);
    };
    if debug_size == 0 {
        return Ok(None);
    }
    let entry_count = usize::try_from(debug_size / DEBUG_DIRECTORY_SIZE as u32)
        .map_err(|_| malformed("debug directory entry count overflow"))?;
    let table_len = entry_count
        .checked_mul(DEBUG_DIRECTORY_SIZE)
        .ok_or_else(|| malformed("debug directory size overflow"))?;
    let bytes = info
        .data_at(data, debug_rva)
        .ok_or_else(|| malformed("debug directory outside of sections"))?;
    let table = bytes
        .get(..table_len)
        .ok_or_else(|| malformed("debug directory truncated"))?;
    for entry in table.as_chunks::<DEBUG_DIRECTORY_SIZE>().0 {
        let entry: &[u8] = entry;
        let kind = layout::read_u32(entry, 12)
            .ok_or_else(|| malformed("truncated debug directory entry"))?;
        if kind != IMAGE_DEBUG_TYPE_CODEVIEW {
            continue;
        }
        let size_of_data = layout::read_u32(entry, 16)
            .ok_or_else(|| malformed("truncated debug directory entry"))?;
        let address = layout::read_u32(entry, 20)
            .ok_or_else(|| malformed("truncated debug directory entry"))?;
        let pointer = layout::read_u32(entry, 24)
            .ok_or_else(|| malformed("truncated debug directory entry"))?;
        let record = debug_data_slice(info, data, address, pointer, size_of_data)?;
        if record.starts_with(b"RSDS") {
            if record.len() < 24 {
                return Err(malformed("truncated CodeView RSDS record"));
            }
            let guid_raw: [u8; 16] = record
                .get(4..20)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| malformed("truncated CodeView RSDS record"))?;
            let age = layout::read_u32(record, 20)
                .ok_or_else(|| malformed("truncated CodeView RSDS record"))?;
            let tail = record.get(24..).unwrap_or(&[]);
            let path_len = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            let pdb_path =
                String::from_utf8_lossy(tail.get(..path_len).unwrap_or(&[])).into_owned();
            return Ok(Some(CodeViewInfo {
                pdb_path,
                guid: guid_raw,
                age,
            }));
        }
    }
    Ok(None)
}

fn debug_data_slice<'d>(
    info: &ImageInfo,
    data: &'d [u8],
    address: u32,
    pointer: u32,
    size: u32,
) -> Result<&'d [u8], PeError> {
    let len = usize::try_from(size).map_err(|_| malformed("debug data size overflow"))?;
    if len == 0 {
        return Ok(&[]);
    }
    if pointer != 0 {
        let start = usize::try_from(pointer)
            .map_err(|_| malformed("debug data pointer outside of file"))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| malformed("debug data range overflow"))?;
        return data
            .get(start..end)
            .ok_or_else(|| malformed("debug data outside of file"));
    }
    if address != 0 {
        let bytes = info
            .data_at(data, address)
            .ok_or_else(|| malformed("debug data outside of sections"))?;
        return bytes
            .get(..len)
            .ok_or_else(|| malformed("debug data truncated"));
    }
    Err(malformed("debug directory entry has no data"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::layout::{self, dir, dll_flags, file_flags, subsystem};

    const LFANEW: usize = 0x80;
    const OPT: usize = LFANEW + layout::NT_SIGNATURE_SIZE + layout::FILE_HEADER_SIZE;
    const OPT_SIZE: usize = 0xF0;
    const SECTION_TABLE: usize = OPT + OPT_SIZE;
    const TEXT_OFFSET: usize = 0x200;
    const DATA_OFFSET: usize = 0x400;
    const TEXT_RVA: u32 = 0x1000;
    const TEXT_SIZE: usize = 0x200;
    const DATA_RVA: u32 = 0x2000;
    const DATA_SIZE: usize = 0x1000;
    const IMAGE_BASE: u64 = 0x1_4000_0000;

    fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        bytes[at..at + value.len()].copy_from_slice(value);
    }

    fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
        put(bytes, at, &value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
        put(bytes, at, &value.to_le_bytes());
    }

    fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
        put(bytes, at, &value.to_le_bytes());
    }

    fn rdata_at(rva: u32) -> usize {
        DATA_OFFSET + (rva - DATA_RVA) as usize
    }

    fn put_rdata(bytes: &mut [u8], rva: u32, value: &[u8]) {
        put(bytes, rdata_at(rva), value);
    }

    fn put_rdata_u32(bytes: &mut [u8], rva: u32, value: u32) {
        put_u32(bytes, rdata_at(rva), value);
    }

    fn put_rdata_u64(bytes: &mut [u8], rva: u32, value: u64) {
        put_u64(bytes, rdata_at(rva), value);
    }

    fn set_directory(bytes: &mut [u8], index: usize, rva: u32, size: u32) {
        let at = OPT + layout::OPT_DATA_DIRECTORY + index * layout::DATA_DIRECTORY_SIZE;
        put_u32(bytes, at, rva);
        put_u32(bytes, at + 4, size);
    }

    fn build_image_with_data_size(data_size: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; DATA_OFFSET + data_size];
        put(&mut bytes, 0, b"MZ");
        put_u32(&mut bytes, layout::DOS_E_LFANEW, LFANEW as u32);
        put(&mut bytes, LFANEW, b"PE\0\0");

        let fh = LFANEW + layout::NT_SIGNATURE_SIZE;
        put_u16(&mut bytes, fh, MACHINE_AMD64);
        put_u16(&mut bytes, fh + 2, 2);
        put_u32(&mut bytes, fh + 4, 0x1234_5678);
        put_u16(&mut bytes, fh + 16, OPT_SIZE as u16);
        put_u16(&mut bytes, fh + 18, file_flags::EXECUTABLE_IMAGE | 0x0020);

        let data_size_u32 = u32::try_from(data_size).unwrap();
        put_u16(&mut bytes, OPT, PE32_PLUS_MAGIC);
        put_u32(
            &mut bytes,
            OPT + layout::OPT_ADDRESS_OF_ENTRY_POINT,
            TEXT_RVA,
        );
        put_u64(&mut bytes, OPT + opt::IMAGE_BASE, IMAGE_BASE);
        put_u32(
            &mut bytes,
            OPT + opt::SIZE_OF_IMAGE,
            DATA_RVA + data_size_u32,
        );
        put_u16(&mut bytes, OPT + opt::SUBSYSTEM, subsystem::WINDOWS_GUI);
        put_u16(
            &mut bytes,
            OPT + layout::OPT_DLL_CHARACTERISTICS,
            dll_flags::DYNAMIC_BASE | dll_flags::NX_COMPAT,
        );
        put_u64(&mut bytes, OPT + opt::STACK_RESERVE, 0x10_0000);
        put_u64(&mut bytes, OPT + opt::STACK_COMMIT, 0x1000);
        put_u32(&mut bytes, OPT + layout::OPT_NUMBER_OF_RVA_AND_SIZES, 16);

        let text = SECTION_TABLE;
        put(&mut bytes, text, b".text");
        put_u32(
            &mut bytes,
            text + section_header::VIRTUAL_SIZE,
            TEXT_SIZE as u32,
        );
        put_u32(&mut bytes, text + section_header::VIRTUAL_ADDRESS, TEXT_RVA);
        put_u32(
            &mut bytes,
            text + section_header::SIZE_OF_RAW_DATA,
            TEXT_SIZE as u32,
        );
        put_u32(
            &mut bytes,
            text + section_header::POINTER_TO_RAW_DATA,
            TEXT_OFFSET as u32,
        );
        put_u32(
            &mut bytes,
            text + section_header::CHARACTERISTICS,
            0x6000_0020,
        );

        let rdata = SECTION_TABLE + SECTION_HEADER_SIZE;
        put(&mut bytes, rdata, b".rdata");
        put_u32(
            &mut bytes,
            rdata + section_header::VIRTUAL_SIZE,
            data_size_u32,
        );
        put_u32(
            &mut bytes,
            rdata + section_header::VIRTUAL_ADDRESS,
            DATA_RVA,
        );
        put_u32(
            &mut bytes,
            rdata + section_header::SIZE_OF_RAW_DATA,
            data_size_u32,
        );
        put_u32(
            &mut bytes,
            rdata + section_header::POINTER_TO_RAW_DATA,
            DATA_OFFSET as u32,
        );
        put_u32(
            &mut bytes,
            rdata + section_header::CHARACTERISTICS,
            0x4000_0040,
        );
        bytes
    }

    fn build_image() -> Vec<u8> {
        build_image_with_data_size(DATA_SIZE)
    }

    fn put_name_record(bytes: &mut [u8], rva: u32, hint: u16, name: &str) {
        let mut record = Vec::with_capacity(2 + name.len() + 1);
        record.extend_from_slice(&hint.to_le_bytes());
        record.extend_from_slice(name.as_bytes());
        record.push(0);
        put_rdata(bytes, rva, &record);
    }

    fn rsds_record(guid: [u8; 16], age: u32, path: &str) -> Vec<u8> {
        let mut record = Vec::with_capacity(4 + 16 + 4 + path.len() + 1);
        record.extend_from_slice(b"RSDS");
        record.extend_from_slice(&guid);
        record.extend_from_slice(&age.to_le_bytes());
        record.extend_from_slice(path.as_bytes());
        record.push(0);
        record
    }

    #[test]
    fn parses_minimal_pe32_plus_headers_and_sections() {
        let bytes = build_image();
        let info = ImageInfo::parse(&bytes).unwrap();
        assert_eq!(info.machine, MACHINE_AMD64);
        assert_eq!(info.characteristics, file_flags::EXECUTABLE_IMAGE | 0x0020);
        assert_eq!(info.timestamp, 0x1234_5678);
        assert_eq!(info.subsystem, subsystem::WINDOWS_GUI);
        assert_eq!(
            info.dll_characteristics,
            dll_flags::DYNAMIC_BASE | dll_flags::NX_COMPAT
        );
        assert_eq!(info.image_base, IMAGE_BASE);
        assert_eq!(info.size_of_image, 0x3000);
        assert_eq!(info.entry_rva, TEXT_RVA);
        assert_eq!(info.stack_reserve, 0x10_0000);
        assert_eq!(info.stack_commit, 0x1000);
        assert_eq!(info.sections.len(), 2);

        let text = &info.sections[0];
        assert_eq!(text.name, ".text");
        assert_eq!(text.rva, TEXT_RVA);
        assert_eq!(text.virtual_size, TEXT_SIZE as u32);
        assert_eq!(text.file_offset, TEXT_OFFSET as u32);
        assert_eq!(text.file_size, TEXT_SIZE as u32);
        assert_eq!(text.characteristics, 0x6000_0020);

        let rdata = &info.sections[1];
        assert_eq!(rdata.name, ".rdata");
        assert_eq!(rdata.rva, DATA_RVA);
        assert_eq!(rdata.virtual_size, DATA_SIZE as u32);
        assert_eq!(rdata.file_offset, DATA_OFFSET as u32);
        assert_eq!(rdata.file_size, DATA_SIZE as u32);
        assert_eq!(rdata.characteristics, 0x4000_0040);

        assert!(!info.is_dll());
        assert!(!info.has_relocations);
        assert!(!info.has_exception_table);
        assert!(!info.has_load_config);
        assert!(info.imports.is_empty());
        assert!(info.delay_imports.is_empty());
        assert!(info.exports.is_empty());
        assert!(info.tls.is_none());
        assert!(info.codeview.is_none());
        assert_eq!(info.import_count(), 0);
        assert_eq!(info.subsystem_name(), "windows-gui");

        assert_eq!(info.rva_to_file_offset(0x1000), Some(0x200));
        assert_eq!(info.rva_to_file_offset(0x11ff), Some(0x3ff));
        assert_eq!(info.rva_to_file_offset(0x1200), None);
        assert_eq!(info.rva_to_file_offset(0x2000), Some(0x400));
        assert_eq!(info.rva_to_file_offset(0x2fff), Some(0x13ff));
        assert_eq!(info.rva_to_file_offset(0x3000), None);
        assert_eq!(info.rva_to_file_offset(0x500), None);
        assert_eq!(
            info.section_for_rva(0x1000).map(|s| s.name.as_str()),
            Some(".text")
        );
        assert_eq!(
            info.section_for_rva(0x2abc).map(|s| s.name.as_str()),
            Some(".rdata")
        );
        assert!(info.section_for_rva(0x1800).is_none());
        assert!(info.section_for_rva(0x1200).is_none());
    }

    #[test]
    fn rva_to_file_offset_respects_virtual_and_zero_sizes() {
        let mut bytes = build_image();
        // Zero virtual size: fall back to the raw size.
        put_u32(&mut bytes, SECTION_TABLE + section_header::VIRTUAL_SIZE, 0);
        // Virtual size smaller than raw size clamps the backed range.
        put_u32(
            &mut bytes,
            SECTION_TABLE + SECTION_HEADER_SIZE + section_header::VIRTUAL_SIZE,
            0x100,
        );
        let info = ImageInfo::parse(&bytes).unwrap();
        assert_eq!(info.rva_to_file_offset(0x11ff), Some(0x3ff));
        assert_eq!(info.rva_to_file_offset(0x1200), None);
        assert_eq!(info.rva_to_file_offset(0x20ff), Some(0x4ff));
        assert_eq!(info.rva_to_file_offset(0x2100), None);
        assert_eq!(
            info.section_for_rva(0x20ff).map(|s| s.name.as_str()),
            Some(".rdata")
        );
        assert!(info.section_for_rva(0x2100).is_none());
    }

    #[test]
    fn rva_to_file_offset_handles_overflowing_sections() {
        let info = ImageInfo {
            sections: vec![
                SectionInfo {
                    name: ".overflow".to_owned(),
                    rva: 0xffff_fff0,
                    virtual_size: 0x20,
                    file_offset: 0xffff_fff8,
                    file_size: 0x20,
                    characteristics: 0,
                },
                SectionInfo {
                    name: ".zero-vsize".to_owned(),
                    rva: 0x1000,
                    virtual_size: 0,
                    file_offset: 0x200,
                    file_size: 0x10,
                    characteristics: 0,
                },
            ],
            ..ImageInfo::default()
        };
        assert_eq!(info.rva_to_file_offset(0xffff_fff8), None);
        assert_eq!(info.rva_to_file_offset(0xffff_ffff), None);
        assert_eq!(info.rva_to_file_offset(0x10), None);
        assert_eq!(info.rva_to_file_offset(0x1000), Some(0x200));
        assert_eq!(info.rva_to_file_offset(0x100f), Some(0x20f));
        assert_eq!(info.rva_to_file_offset(0x1010), None);
        assert_eq!(
            info.section_for_rva(0x100f).map(|s| s.name.as_str()),
            Some(".zero-vsize")
        );
        assert!(info.section_for_rva(0x1010).is_none());
    }

    #[test]
    fn rejects_truncated_or_non_pe_input() {
        assert!(matches!(ImageInfo::parse(&[]), Err(PeError::Malformed(_))));
        assert!(matches!(
            ImageInfo::parse(b"MZ"),
            Err(PeError::Malformed(_))
        ));

        let valid = build_image();
        // Every prefix shorter than the full image is missing section data
        // and must be rejected without panicking.
        for len in 0..valid.len() {
            assert!(ImageInfo::parse(&valid[..len]).is_err(), "len {len}");
        }

        let mut no_mz = valid.clone();
        no_mz[0] = b'X';
        assert!(matches!(
            ImageInfo::parse(&no_mz),
            Err(PeError::Malformed(_))
        ));

        let mut no_signature = valid.clone();
        no_signature[LFANEW] = b'X';
        assert!(matches!(
            ImageInfo::parse(&no_signature),
            Err(PeError::Malformed(_))
        ));

        let mut huge_lfanew = valid.clone();
        put_u32(&mut huge_lfanew, layout::DOS_E_LFANEW, 0xffff_fff0);
        assert!(matches!(
            ImageInfo::parse(&huge_lfanew),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_wrong_machine_and_optional_magic() {
        let mut bytes = build_image();
        put_u16(&mut bytes, LFANEW + 4, 0xAA64);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Unsupported(_))
        ));

        let mut bytes = build_image();
        put_u16(&mut bytes, OPT, PE32_MAGIC);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Unsupported(_))
        ));

        let mut bytes = build_image();
        put_u16(&mut bytes, OPT, 0x999);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_invalid_section_table_and_data_directory_count() {
        let mut bytes = build_image();
        put_u16(&mut bytes, LFANEW + 4 + fh::NUMBER_OF_SECTIONS, 0xFFFF);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));

        let mut bytes = build_image();
        put_u32(
            &mut bytes,
            OPT + layout::OPT_NUMBER_OF_RVA_AND_SIZES,
            MAX_DATA_DIRECTORIES + 1,
        );
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));

        let mut bytes = build_image();
        // Optional header too small for 16 declared directories.
        put_u16(&mut bytes, LFANEW + 4 + fh::SIZE_OF_OPTIONAL_HEADER, 0xE0);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));

        let mut bytes = build_image();
        put_u32(
            &mut bytes,
            SECTION_TABLE + SECTION_HEADER_SIZE + section_header::SIZE_OF_RAW_DATA,
            0xffff_ffff,
        );
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn mutation_of_headers_never_panics() {
        let valid = build_image();
        for index in 0..0x200 {
            for value in [0u8, 0xFF] {
                if valid[index] == value {
                    continue;
                }
                let mut bytes = valid.clone();
                bytes[index] = value;
                let _ = ImageInfo::parse(&bytes);
            }
        }
    }

    fn import_fixture() -> Vec<u8> {
        let mut bytes = build_image();
        // Zero recorded directory size still walks until the null descriptor.
        set_directory(&mut bytes, dir::IMPORT, 0x2000, 0);
        // Module A: OriginalFirstThunk + Name + FirstThunk.
        put_rdata_u32(&mut bytes, 0x2000, 0x2100);
        put_rdata_u32(&mut bytes, 0x2000 + 12, 0x2200);
        put_rdata_u32(&mut bytes, 0x2000 + 16, 0x2300);
        // Module B: no OriginalFirstThunk, fall back to the IAT as name table.
        put_rdata_u32(&mut bytes, 0x2014 + 12, 0x2220);
        put_rdata_u32(&mut bytes, 0x2014 + 16, 0x2340);
        // Null descriptor at 0x2028 stays zero.

        // Lookup table A: named, named, ordinal, zero.
        put_rdata_u64(&mut bytes, 0x2100, u64::from(0x2260u32));
        put_rdata_u64(&mut bytes, 0x2108, u64::from(0x2280u32));
        put_rdata_u64(&mut bytes, 0x2110, IMAGE_ORDINAL_FLAG64 | 7);
        // Module B's IAT doubles as its lookup table: ordinal then named.
        put_rdata_u64(&mut bytes, 0x2340, IMAGE_ORDINAL_FLAG64 | 42);
        put_rdata_u64(&mut bytes, 0x2348, u64::from(0x2240u32));

        put_rdata(&mut bytes, 0x2200, b"dep_a.dll\0");
        put_rdata(&mut bytes, 0x2220, b"dep_b.dll\0");
        put_name_record(&mut bytes, 0x2240, 7, "FuncB");
        put_name_record(&mut bytes, 0x2260, 5, "FuncA");
        put_name_record(&mut bytes, 0x2280, 6, "FuncA2");
        bytes
    }

    #[test]
    fn parses_imports_with_names_ordinals_and_iat_fallback() {
        let bytes = import_fixture();
        let info = ImageInfo::parse(&bytes).unwrap();
        assert_eq!(info.imports.len(), 2);

        let a = &info.imports[0];
        assert_eq!(a.dll, "dep_a.dll");
        assert_eq!(a.entries.len(), 3);
        assert_eq!(
            a.entries[0].symbol,
            ImportSymbol::Name {
                hint: 5,
                name: "FuncA".to_owned()
            }
        );
        assert_eq!(a.entries[0].iat_slot_rva, 0x2300);
        assert_eq!(
            a.entries[1].symbol,
            ImportSymbol::Name {
                hint: 6,
                name: "FuncA2".to_owned()
            }
        );
        assert_eq!(a.entries[1].iat_slot_rva, 0x2308);
        assert_eq!(a.entries[2].symbol, ImportSymbol::Ordinal(7));
        assert_eq!(a.entries[2].iat_slot_rva, 0x2310);

        let b = &info.imports[1];
        assert_eq!(b.dll, "dep_b.dll");
        assert_eq!(b.entries.len(), 2);
        assert_eq!(b.entries[0].symbol, ImportSymbol::Ordinal(42));
        assert_eq!(b.entries[0].iat_slot_rva, 0x2340);
        assert_eq!(
            b.entries[1].symbol,
            ImportSymbol::Name {
                hint: 7,
                name: "FuncB".to_owned()
            }
        );
        assert_eq!(b.entries[1].iat_slot_rva, 0x2348);

        assert_eq!(info.import_count(), 5);
        assert_eq!(ImportSymbol::Ordinal(42).to_string(), "#42");
        assert_eq!(
            ImportSymbol::Name {
                hint: 0,
                name: "FuncA".to_owned()
            }
            .to_string(),
            "FuncA"
        );
    }

    #[test]
    fn rejects_malformed_import_tables() {
        // IAT slots past SizeOfImage.
        let mut bad = import_fixture();
        put_u32(&mut bad, OPT + opt::SIZE_OF_IMAGE, 0x2308);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        // Unterminated lookup table at the end of the section.
        let mut bad = import_fixture();
        put_rdata_u32(&mut bad, 0x2000, 0x2ff8);
        put_rdata_u64(&mut bad, 0x2ff8, u64::from(0x2260u32));
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        // Descriptor without an IAT.
        let mut bad = import_fixture();
        put_rdata_u32(&mut bad, 0x2014 + 16, 0);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        // Descriptor table runs off the end without a null terminator.
        let mut bad = import_fixture();
        set_directory(&mut bad, dir::IMPORT, 0x2f90, 0);
        for index in 0..5u32 {
            let at = 0x2f90 + index * 20;
            put_rdata_u32(&mut bad, at, 0x2100);
            put_rdata_u32(&mut bad, at + 12, 0x2200);
            put_rdata_u32(&mut bad, at + 16, 0x2300);
        }
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));
    }

    #[test]
    fn parses_delay_imports() {
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DELAY_IMPORT, 0x2400, 64);
        put_rdata_u32(&mut bytes, 0x2400, 1);
        put_rdata_u32(&mut bytes, 0x2400 + 4, 0x2500);
        put_rdata_u32(&mut bytes, 0x2400 + 12, 0x2520);
        put_rdata_u32(&mut bytes, 0x2400 + 16, 0x2540);
        put_rdata(&mut bytes, 0x2500, b"dep_c.dll\0");
        put_rdata_u64(&mut bytes, 0x2540, u64::from(0x2580u32));
        put_name_record(&mut bytes, 0x2580, 3, "DelayFunc");

        let info = ImageInfo::parse(&bytes).unwrap();
        assert!(info.imports.is_empty());
        assert_eq!(info.delay_imports.len(), 1);
        let module = &info.delay_imports[0];
        assert_eq!(module.dll, "dep_c.dll");
        assert_eq!(module.entries.len(), 1);
        assert_eq!(
            module.entries[0].symbol,
            ImportSymbol::Name {
                hint: 3,
                name: "DelayFunc".to_owned()
            }
        );
        assert_eq!(module.entries[0].iat_slot_rva, 0x2520);
        assert_eq!(info.import_count(), 1);

        // Older descriptors without the RVA bit still work when fields are RVAs.
        let mut old_style = bytes.clone();
        put_rdata_u32(&mut old_style, 0x2400, 0);
        let info = ImageInfo::parse(&old_style).unwrap();
        assert_eq!(info.delay_imports[0].entries.len(), 1);

        let mut bad = bytes.clone();
        put_rdata_u32(&mut bad, 0x2400 + 4, 0);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = bytes.clone();
        put_rdata_u32(&mut bad, 0x2400 + 16, 0);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = bytes;
        set_directory(&mut bad, dir::DELAY_IMPORT, 0x2ff0, 32);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));
    }

    fn export_fixture() -> Vec<u8> {
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::EXPORT, 0x2400, 0x80);
        // Export directory at 0x2400.
        put_rdata_u32(&mut bytes, 0x2400 + 12, 0x2480);
        put_rdata_u32(&mut bytes, 0x2400 + 16, 10);
        put_rdata_u32(&mut bytes, 0x2400 + 20, 5);
        put_rdata_u32(&mut bytes, 0x2400 + 24, 3);
        put_rdata_u32(&mut bytes, 0x2400 + 28, 0x2500);
        put_rdata_u32(&mut bytes, 0x2400 + 32, 0x2520);
        put_rdata_u32(&mut bytes, 0x2400 + 36, 0x2540);

        put_rdata(&mut bytes, 0x2430, b"other.Func\0");
        put_rdata(&mut bytes, 0x2440, b"other.#9\0");
        put_rdata(&mut bytes, 0x2480, b"sample.dll\0");
        put_rdata(&mut bytes, 0x24a0, b"FuncOne\0");
        put_rdata(&mut bytes, 0x24b0, b"ForwardName\0");
        put_rdata(&mut bytes, 0x24c0, b"ForwardOrdinal\0");

        for (index, value) in [0x1000u32, 0, 0x2430, 0x2440, 0x1010]
            .into_iter()
            .enumerate()
        {
            put_rdata_u32(&mut bytes, 0x2500 + (index as u32) * 4, value);
        }
        for (index, value) in [0x24a0u32, 0x24b0, 0x24c0].into_iter().enumerate() {
            put_rdata_u32(&mut bytes, 0x2520 + (index as u32) * 4, value);
        }
        for (index, value) in [0u16, 2, 3].into_iter().enumerate() {
            let at = rdata_at(0x2540) + index * 2;
            put_u16(&mut bytes, at, value);
        }
        bytes
    }

    #[test]
    fn parses_exports_including_forwarders_and_gaps() {
        let bytes = export_fixture();
        let info = ImageInfo::parse(&bytes).unwrap();
        assert_eq!(info.exports.len(), 4);

        let first = &info.exports[0];
        assert_eq!(first.name.as_deref(), Some("FuncOne"));
        assert_eq!(first.ordinal, 10);
        assert_eq!(first.rva, Some(0x1000));
        assert!(first.forward.is_none());

        let second = &info.exports[1];
        assert_eq!(second.name.as_deref(), Some("ForwardName"));
        assert_eq!(second.ordinal, 12);
        assert_eq!(second.rva, None);
        assert_eq!(second.forward.as_deref(), Some("other.Func"));

        let third = &info.exports[2];
        assert_eq!(third.name.as_deref(), Some("ForwardOrdinal"));
        assert_eq!(third.ordinal, 13);
        assert_eq!(third.rva, None);
        assert_eq!(third.forward.as_deref(), Some("other.#9"));

        let fourth = &info.exports[3];
        assert_eq!(fourth.name, None);
        assert_eq!(fourth.ordinal, 14);
        assert_eq!(fourth.rva, Some(0x1010));
        assert!(fourth.forward.is_none());
    }

    #[test]
    fn rejects_malformed_export_tables() {
        let mut bad = export_fixture();
        put_u16(&mut bad, rdata_at(0x2540), 5);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = export_fixture();
        put_rdata_u32(&mut bad, 0x2400 + 28, 0x2ff0);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = export_fixture();
        put_rdata(&mut bad, 0x2430, b"badforward\0");
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = export_fixture();
        put_rdata(&mut bad, 0x2440, b"other.#abc\0");
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = export_fixture();
        set_directory(&mut bad, dir::EXPORT, 0x2ff0, 0x80);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));
    }

    fn tls_fixture(callbacks: &[u64]) -> Vec<u8> {
        let mut bytes = build_image();
        let directory_rva = 0x2800u32;
        let array_rva = 0x2840u32;
        set_directory(&mut bytes, dir::TLS, directory_rva, 40);
        put_rdata_u64(
            &mut bytes,
            directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32,
            IMAGE_BASE + u64::from(array_rva),
        );
        let mut array = Vec::with_capacity((callbacks.len() + 1) * 8);
        for &va in callbacks {
            array.extend_from_slice(&va.to_le_bytes());
        }
        array.extend_from_slice(&0u64.to_le_bytes());
        put_rdata(&mut bytes, array_rva, &array);
        bytes
    }

    #[test]
    fn parses_tls_callbacks() {
        let bytes = tls_fixture(&[IMAGE_BASE + 0x1000, IMAGE_BASE + 0x1010]);
        let info = ImageInfo::parse(&bytes).unwrap();
        let tls = info.tls.unwrap();
        assert_eq!(tls.directory_rva, 0x2800);
        assert_eq!(tls.callbacks_va, IMAGE_BASE + 0x2840);
        assert_eq!(tls.callback_rvas, vec![0x1000, 0x1010]);

        let mut no_callbacks = tls_fixture(&[]);
        put_rdata_u64(&mut no_callbacks, 0x2800 + 24, 0);
        let tls = ImageInfo::parse(&no_callbacks).unwrap().tls.unwrap();
        assert_eq!(tls.callbacks_va, 0);
        assert!(tls.callback_rvas.is_empty());
    }

    #[test]
    fn tls_callback_walk_is_bounded_at_1024() {
        let directory_rva = 0x2000u32;
        let array_rva = 0x2100u32;
        let count = 1100usize;
        let data_size = 0x4000;
        let mut bytes = build_image_with_data_size(data_size);
        set_directory(&mut bytes, dir::TLS, directory_rva, 40);
        put_rdata_u64(
            &mut bytes,
            directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32,
            IMAGE_BASE + u64::from(array_rva),
        );
        let mut array = vec![0u8; (count + 1) * 8];
        for slot in array.as_chunks_mut::<8>().0.iter_mut().take(count) {
            *slot = (IMAGE_BASE + 0x1000).to_le_bytes();
        }
        put_rdata(&mut bytes, array_rva, &array);
        let info = ImageInfo::parse(&bytes).unwrap();
        let tls = info.tls.unwrap();
        assert_eq!(tls.callback_rvas.len(), MAX_TLS_CALLBACKS);
        assert!(tls.callback_rvas.iter().all(|&rva| rva == 0x1000));
    }

    #[test]
    fn rejects_malformed_tls_directories() {
        let mut bad = tls_fixture(&[IMAGE_BASE + 0x1000]);
        put_rdata_u64(&mut bad, 0x2800 + 24, IMAGE_BASE - 8);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = tls_fixture(&[IMAGE_BASE + 0x1000]);
        put_rdata_u64(&mut bad, 0x2800 + 24, IMAGE_BASE + 0x9000);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let bad = tls_fixture(&[0x1000]);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = tls_fixture(&[]);
        set_directory(&mut bad, dir::TLS, 0x2ff0, 40);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));

        let mut bad = tls_fixture(&[]);
        set_directory(&mut bad, dir::TLS, 0x9000, 40);
        assert!(matches!(ImageInfo::parse(&bad), Err(PeError::Malformed(_))));
    }

    #[test]
    fn parses_codeview_rsds_record() {
        let guid: [u8; 16] = std::array::from_fn(|index| index as u8);
        let record = rsds_record(guid, 3, "sample.pdb");
        let data_rva = 0x2600u32;
        let debug_rva = 0x2700u32;
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 28);
        let entry = rdata_at(debug_rva);
        put_u32(&mut bytes, entry + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, entry + 16, record.len() as u32);
        put_u32(&mut bytes, entry + 20, data_rva);
        put_u32(&mut bytes, entry + 24, rdata_at(data_rva) as u32);
        put_rdata(&mut bytes, data_rva, &record);

        let info = ImageInfo::parse(&bytes).unwrap();
        let cv = info.codeview.unwrap();
        assert_eq!(cv.pdb_path, "sample.pdb");
        assert_eq!(cv.guid, guid);
        assert_eq!(cv.age, 3);
        assert_eq!(cv.symbol_key(), "030201000504070608090A0B0C0D0E0F3");

        // PointerToRawData == 0 falls back to AddressOfRawData.
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 28);
        put_u32(&mut bytes, entry + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, entry + 16, record.len() as u32);
        put_u32(&mut bytes, entry + 20, data_rva);
        put_u32(&mut bytes, entry + 24, 0);
        put_rdata(&mut bytes, data_rva, &record);
        let cv = ImageInfo::parse(&bytes).unwrap().codeview.unwrap();
        assert_eq!(cv.pdb_path, "sample.pdb");
    }

    #[test]
    fn codeview_scan_skips_other_debug_entries() {
        let guid: [u8; 16] = std::array::from_fn(|index| index as u8);
        let record = rsds_record(guid, 7, "sample.pdb");
        let data_rva = 0x2600u32;
        let debug_rva = 0x2700u32;
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 56);
        let first = rdata_at(debug_rva);
        put_u32(&mut bytes, first + 12, 4);
        let second = first + DEBUG_DIRECTORY_SIZE;
        put_u32(&mut bytes, second + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, second + 16, record.len() as u32);
        put_u32(&mut bytes, second + 20, data_rva);
        put_u32(&mut bytes, second + 24, rdata_at(data_rva) as u32);
        put_rdata(&mut bytes, data_rva, &record);
        let cv = ImageInfo::parse(&bytes).unwrap().codeview.unwrap();
        assert_eq!(cv.age, 7);
        assert_eq!(cv.pdb_path, "sample.pdb");

        // Non-RSDS CodeView records are ignored.
        let mut bytes = build_image();
        let entry = rdata_at(debug_rva);
        let mut record = rsds_record(guid, 1, "sample.pdb");
        record[0..4].copy_from_slice(b"NB10");
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 28);
        put_u32(&mut bytes, entry + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, entry + 16, record.len() as u32);
        put_u32(&mut bytes, entry + 20, data_rva);
        put_u32(&mut bytes, entry + 24, rdata_at(data_rva) as u32);
        put_rdata(&mut bytes, data_rva, &record);
        assert!(ImageInfo::parse(&bytes).unwrap().codeview.is_none());
    }

    #[test]
    fn rejects_malformed_codeview_records() {
        let guid: [u8; 16] = [0; 16];
        let data_rva = 0x2600u32;
        let debug_rva = 0x2700u32;
        let entry = rdata_at(debug_rva);

        // Truncated RSDS payload.
        let mut bytes = build_image();
        let record = b"RSDS\x00\x01";
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 28);
        put_u32(&mut bytes, entry + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, entry + 16, record.len() as u32);
        put_u32(&mut bytes, entry + 20, data_rva);
        put_u32(&mut bytes, entry + 24, rdata_at(data_rva) as u32);
        put_rdata(&mut bytes, data_rva, record);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));

        // Data pointer outside the file.
        let record = rsds_record(guid, 1, "sample.pdb");
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DEBUG, debug_rva, 28);
        put_u32(&mut bytes, entry + 12, IMAGE_DEBUG_TYPE_CODEVIEW);
        put_u32(&mut bytes, entry + 16, record.len() as u32);
        put_u32(&mut bytes, entry + 20, data_rva);
        put_u32(&mut bytes, entry + 24, 0xffff_fff0);
        put_rdata(&mut bytes, data_rva, &record);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));

        // Debug directory table truncated by the end of its section.
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::DEBUG, 0x2ff0, 28);
        assert!(matches!(
            ImageInfo::parse(&bytes),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn reports_directory_presence_flags() {
        let mut bytes = build_image();
        set_directory(&mut bytes, dir::BASERELOC, 0x2000, 16);
        set_directory(&mut bytes, dir::EXCEPTION, 0x2020, 8);
        set_directory(&mut bytes, dir::LOAD_CONFIG, 0x2040, 8);
        let info = ImageInfo::parse(&bytes).unwrap();
        assert!(info.has_relocations);
        assert!(info.has_exception_table);
        assert!(info.has_load_config);
        assert!(!info.is_dll());

        let mut stripped = bytes.clone();
        put_u16(
            &mut stripped,
            LFANEW + layout::NT_SIGNATURE_SIZE + layout::FILE_HEADER_CHARACTERISTICS,
            file_flags::RELOCS_STRIPPED | file_flags::DLL,
        );
        let info = ImageInfo::parse(&stripped).unwrap();
        assert!(!info.has_relocations);
        assert!(info.is_dll());

        let mut empty = bytes.clone();
        set_directory(&mut empty, dir::BASERELOC, 0, 16);
        set_directory(&mut empty, dir::EXCEPTION, 0x2020, 0);
        set_directory(&mut empty, dir::LOAD_CONFIG, 0, 0);
        let info = ImageInfo::parse(&empty).unwrap();
        assert!(!info.has_relocations);
        assert!(!info.has_exception_table);
        assert!(!info.has_load_config);
    }
}

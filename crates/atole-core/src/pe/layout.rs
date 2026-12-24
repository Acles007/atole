//! Raw byte offsets of PE32+ header fields.

pub const DOS_E_LFANEW: usize = 0x3C;
pub const NT_SIGNATURE_SIZE: usize = 4;
pub const FILE_HEADER_SIZE: usize = 20;
pub const FILE_HEADER_CHARACTERISTICS: usize = 18;
pub const OPT_ADDRESS_OF_ENTRY_POINT: usize = 16;
pub const OPT_CHECKSUM: usize = 64;
pub const OPT_DLL_CHARACTERISTICS: usize = 70;
pub const OPT_NUMBER_OF_RVA_AND_SIZES: usize = 108;
pub const OPT_DATA_DIRECTORY: usize = 112;
pub const DATA_DIRECTORY_SIZE: usize = 8;
pub const TLS64_ADDRESS_OF_CALLBACKS: usize = 24;

pub mod dir {
    pub const EXPORT: usize = 0;
    pub const IMPORT: usize = 1;
    pub const EXCEPTION: usize = 3;
    pub const BASERELOC: usize = 5;
    pub const DEBUG: usize = 6;
    pub const TLS: usize = 9;
    pub const LOAD_CONFIG: usize = 10;
    pub const BOUND_IMPORT: usize = 11;
    pub const IAT: usize = 12;
    pub const DELAY_IMPORT: usize = 13;
}

pub mod file_flags {
    pub const RELOCS_STRIPPED: u16 = 0x0001;
    pub const EXECUTABLE_IMAGE: u16 = 0x0002;
    pub const DLL: u16 = 0x2000;
}

pub mod dll_flags {
    pub const HIGH_ENTROPY_VA: u16 = 0x0020;
    pub const DYNAMIC_BASE: u16 = 0x0040;
    pub const FORCE_INTEGRITY: u16 = 0x0080;
    pub const NX_COMPAT: u16 = 0x0100;
    pub const APPCONTAINER: u16 = 0x1000;
    pub const GUARD_CF: u16 = 0x4000;
}

pub mod subsystem {
    pub const WINDOWS_GUI: u16 = 2;
    pub const WINDOWS_CUI: u16 = 3;
    pub const XBOX: u16 = 14;
    pub const XBOX_CODE_CATALOG: u16 = 17;
}

pub fn optional_header_offset(data: &[u8]) -> Option<usize> {
    let lfanew = read_u32(data, DOS_E_LFANEW)? as usize;
    lfanew.checked_add(NT_SIGNATURE_SIZE + FILE_HEADER_SIZE)
}

pub fn file_header_offset(data: &[u8]) -> Option<usize> {
    let lfanew = read_u32(data, DOS_E_LFANEW)? as usize;
    lfanew.checked_add(NT_SIGNATURE_SIZE)
}

pub fn data_directory_offset(data: &[u8], index: usize) -> Option<usize> {
    let opt = optional_header_offset(data)?;
    let count = read_u32(data, opt.checked_add(OPT_NUMBER_OF_RVA_AND_SIZES)?)? as usize;
    if index >= count {
        return None;
    }
    opt.checked_add(OPT_DATA_DIRECTORY)?
        .checked_add(index.checked_mul(DATA_DIRECTORY_SIZE)?)
}

pub fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(data.get(at..end)?.try_into().ok()?))
}

pub fn read_u64(data: &[u8], at: usize) -> Option<u64> {
    let end = at.checked_add(8)?;
    Some(u64::from_le_bytes(data.get(at..end)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(lfanew: u32, dirs: u32) -> Vec<u8> {
        let opt = lfanew as usize + NT_SIGNATURE_SIZE + FILE_HEADER_SIZE;
        let mut data = vec![0u8; opt + OPT_DATA_DIRECTORY + 8 * dirs as usize];
        data[DOS_E_LFANEW..DOS_E_LFANEW + 4].copy_from_slice(&lfanew.to_le_bytes());
        data[opt + OPT_NUMBER_OF_RVA_AND_SIZES..opt + OPT_NUMBER_OF_RVA_AND_SIZES + 4]
            .copy_from_slice(&dirs.to_le_bytes());
        data
    }

    #[test]
    fn header_offsets_are_derived_from_e_lfanew() {
        let data = header(0x80, 16);
        assert_eq!(file_header_offset(&data), Some(0x84));
        assert_eq!(optional_header_offset(&data), Some(0x98));

        let truncated = [0u8; DOS_E_LFANEW + 3];
        assert_eq!(file_header_offset(&truncated), None);
        assert_eq!(optional_header_offset(&truncated), None);
    }

    #[test]
    fn data_directory_offset_respects_the_declared_count() {
        let mut data = header(0x40, 16);
        let opt = 0x40 + NT_SIGNATURE_SIZE + FILE_HEADER_SIZE;
        let first = opt + OPT_DATA_DIRECTORY;
        let last = first + 15 * DATA_DIRECTORY_SIZE;
        assert_eq!(data_directory_offset(&data, 0), Some(first));
        assert_eq!(data_directory_offset(&data, 15), Some(last));
        assert_eq!(data_directory_offset(&data, 16), None);
        assert_eq!(data_directory_offset(&data, usize::MAX), None);

        // A smaller declared count hides later entries even if bytes exist.
        data[opt + OPT_NUMBER_OF_RVA_AND_SIZES..opt + OPT_NUMBER_OF_RVA_AND_SIZES + 4]
            .copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            data_directory_offset(&data, 1),
            Some(first + DATA_DIRECTORY_SIZE)
        );
        assert_eq!(data_directory_offset(&data, 2), None);

        // Truncating the count or the directory entry returns None.
        let without_count = &data[..opt + OPT_NUMBER_OF_RVA_AND_SIZES + 3];
        assert_eq!(data_directory_offset(without_count, 0), None);
        let mut no_count_header = header(0x40, 16);
        no_count_header.resize(opt + OPT_NUMBER_OF_RVA_AND_SIZES, 0);
        assert_eq!(data_directory_offset(&no_count_header, 0), None);

        // Zero directories: even index 0 is absent.
        let empty = header(0x40, 0);
        assert_eq!(data_directory_offset(&empty, 0), None);
    }

    #[test]
    fn integer_reads_are_bounded_and_checked() {
        let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(read_u32(&bytes, 0), Some(0x0403_0201));
        assert_eq!(read_u32(&bytes, 4), Some(0x0807_0605));
        assert_eq!(read_u32(&bytes, 5), None);
        assert_eq!(read_u32(&bytes, 9), None);
        assert_eq!(read_u32(&bytes, usize::MAX), None);
        assert_eq!(read_u64(&bytes, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(read_u64(&bytes, 1), None);
        assert_eq!(read_u64(&bytes, usize::MAX), None);
        assert_eq!(read_u64(&[], 0), None);
    }
}

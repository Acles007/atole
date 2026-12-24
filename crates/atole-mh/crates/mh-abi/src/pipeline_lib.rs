//! Binary contract `pipeline_lib.bin` (MHPL v1, Hito 7 Fase 2).
//!
//! Byte-for-byte mirror of `refs/mesh-hybrid-cpp/shared/pipeline_lib_cache.h`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::crc32::crc32_ieee;
use crate::pso_cache::write_atomic;

pub const MAGIC: u32 = 0x4C50_484D; // "MHPL" LE
pub const VERSION: u16 = 1;
pub const HEADER_SIZE: u32 = 64;
pub const MAX_BLOB_BYTES: u64 = 256 << 20; // 256 MiB

pub const HEADER_CRC_OFFSET: usize = 44;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineLibHeader {
    pub magic: u32,
    pub version: u16,
    pub header_size: u16,
    pub convert_abi: u32,
    pub entry_count: u32,
    pub adapter_luid: u64,
    pub driver_version: u64,
    pub blob_size: u64,
    pub blob_crc32: u32,
    pub header_crc32: u32,
    pub reserved: [u32; 4],
}

impl PipelineLibHeader {
    pub fn to_le_bytes(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.header_size.to_le_bytes());
        b[8..12].copy_from_slice(&self.convert_abi.to_le_bytes());
        b[12..16].copy_from_slice(&self.entry_count.to_le_bytes());
        b[16..24].copy_from_slice(&self.adapter_luid.to_le_bytes());
        b[24..32].copy_from_slice(&self.driver_version.to_le_bytes());
        b[32..40].copy_from_slice(&self.blob_size.to_le_bytes());
        b[40..44].copy_from_slice(&self.blob_crc32.to_le_bytes());
        b[44..48].copy_from_slice(&self.header_crc32.to_le_bytes());
        b[48..52].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[52..56].copy_from_slice(&self.reserved[1].to_le_bytes());
        b[56..60].copy_from_slice(&self.reserved[2].to_le_bytes());
        b[60..64].copy_from_slice(&self.reserved[3].to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 64]) -> Self {
        Self {
            magic: read_u32(b, 0),
            version: read_u16(b, 4),
            header_size: read_u16(b, 6),
            convert_abi: read_u32(b, 8),
            entry_count: read_u32(b, 12),
            adapter_luid: read_u64(b, 16),
            driver_version: read_u64(b, 24),
            blob_size: read_u64(b, 32),
            blob_crc32: read_u32(b, 40),
            header_crc32: read_u32(b, 44),
            reserved: [
                read_u32(b, 48),
                read_u32(b, 52),
                read_u32(b, 56),
                read_u32(b, 60),
            ],
        }
    }

    pub fn compute_header_crc(&self) -> u32 {
        let mut h = *self;
        h.header_crc32 = 0;
        crc32_ieee(&h.to_le_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineLibFile {
    pub entry_count: u32,
    pub adapter_luid: u64,
    pub driver_version: u64,
    pub convert_abi: u32,
    pub blob: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineLibError(pub String);

impl fmt::Display for PipelineLibError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PipelineLibError {}

/// Canonical deterministic pipeline key shared between `mesh_warmer.exe` and `d3d12.dll`.
///
/// Format: `mh_<layout16>_<stage>_<crc8>_<aux16>`.
pub fn make_pipeline_key(layout_hash: u64, stage: u32, bundle_crc32: u32, aux_hash: u64) -> String {
    format!("mh_{layout_hash:016x}_{stage}_{bundle_crc32:08x}_{aux_hash:016x}")
}

/// Computes the default `pipeline_lib.bin` path as a sibling of `cache_root`'s leaf directory.
///
/// Mirrors `mh::pipeline_lib::DefaultPipelineLibPath`.
pub fn default_pipeline_lib_path(cache_root: &Path) -> PathBuf {
    let mut p = cache_root.to_path_buf();
    if !p.as_os_str().is_empty() && p.file_name().is_none() {
        p.pop();
    }
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("pipeline_lib.bin"),
        _ => PathBuf::from("pipeline_lib.bin"),
    }
}

impl PipelineLibFile {
    /// Serializes a pipeline library blob into MHPL v1 bytes.
    pub fn to_bytes(
        adapter_luid: u64,
        driver_version: u64,
        convert_abi: u32,
        entry_count: u32,
        blob: &[u8],
    ) -> Result<Vec<u8>, PipelineLibError> {
        if blob.is_empty() {
            return Err(PipelineLibError("empty blob".to_string()));
        }
        if blob.len() as u64 > MAX_BLOB_BYTES {
            return Err(PipelineLibError("blob too large".to_string()));
        }
        let mut h = PipelineLibHeader {
            magic: MAGIC,
            version: VERSION,
            header_size: HEADER_SIZE as u16,
            convert_abi,
            entry_count,
            adapter_luid,
            driver_version,
            blob_size: blob.len() as u64,
            blob_crc32: crc32_ieee(blob),
            header_crc32: 0,
            reserved: [0; 4],
        };
        h.header_crc32 = h.compute_header_crc();

        let mut out = Vec::with_capacity(HEADER_SIZE as usize + blob.len());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(blob);
        Ok(out)
    }

    /// Parses and validates an MHPL v1 buffer against expected runtime identity.
    pub fn from_bytes(
        data: &[u8],
        expected_adapter_luid: u64,
        expected_driver_version: u64,
        expected_convert_abi: u32,
    ) -> Result<Self, PipelineLibError> {
        let err = |msg: &str| Err(PipelineLibError(msg.to_string()));
        let file_len = data.len() as u64;
        if file_len < u64::from(HEADER_SIZE) {
            return err("file too small");
        }
        if file_len > u64::from(HEADER_SIZE) + MAX_BLOB_BYTES {
            return err("file too large");
        }
        let hdr_arr: &[u8; 64] = data[..64]
            .try_into()
            .map_err(|_| PipelineLibError("header read failed".to_string()))?;
        let h = PipelineLibHeader::from_le_bytes(hdr_arr);

        if h.magic != MAGIC {
            return err("bad magic");
        }
        if h.version != VERSION {
            return err("unsupported version");
        }
        if h.header_size != HEADER_SIZE as u16 {
            return err("bad header_size");
        }
        if h.reserved != [0; 4] {
            return err("bad reserved fields");
        }
        if h.compute_header_crc() != h.header_crc32 {
            return err("header crc mismatch");
        }
        if h.blob_size == 0 || h.blob_size > MAX_BLOB_BYTES {
            return err("bad blob_size");
        }
        if file_len != u64::from(HEADER_SIZE) + h.blob_size {
            return err("file size mismatch");
        }
        if h.convert_abi != expected_convert_abi {
            return err("convert_abi mismatch");
        }
        if h.adapter_luid != expected_adapter_luid {
            return err("adapter_luid mismatch");
        }
        if h.driver_version != expected_driver_version {
            return err("driver_version mismatch");
        }

        let blob = &data[HEADER_SIZE as usize..];
        if crc32_ieee(blob) != h.blob_crc32 {
            return err("blob crc mismatch");
        }

        Ok(Self {
            entry_count: h.entry_count,
            adapter_luid: h.adapter_luid,
            driver_version: h.driver_version,
            convert_abi: h.convert_abi,
            blob: blob.to_vec(),
        })
    }

    pub fn load_file(
        path: &Path,
        expected_adapter_luid: u64,
        expected_driver_version: u64,
        expected_convert_abi: u32,
    ) -> Result<Self, PipelineLibError> {
        let meta = fs::metadata(path).map_err(|_| PipelineLibError("open failed".to_string()))?;
        if meta.len() > u64::from(HEADER_SIZE) + MAX_BLOB_BYTES {
            return Err(PipelineLibError("file too large".to_string()));
        }
        let bytes = fs::read(path).map_err(|_| PipelineLibError("open failed".to_string()))?;
        Self::from_bytes(
            &bytes,
            expected_adapter_luid,
            expected_driver_version,
            expected_convert_abi,
        )
    }

    pub fn save_file(
        path: &Path,
        adapter_luid: u64,
        driver_version: u64,
        convert_abi: u32,
        entry_count: u32,
        blob: &[u8],
    ) -> Result<(), PipelineLibError> {
        if path.as_os_str().is_empty() {
            return Err(PipelineLibError("empty path".to_string()));
        }
        let bytes = Self::to_bytes(adapter_luid, driver_version, convert_abi, entry_count, blob)?;
        write_atomic(path, &bytes).map_err(PipelineLibError)
    }
}

#[inline]
fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

//! Binary contract `pso_cache.bin` v2 (Hito 5B / Hito 6.1 / Hito 7 Fase 3).
//!
//! Byte-for-byte mirror of `refs/mesh-hybrid-cpp/shared/pso_cache.h`.
//! Stages cover `0..=5` (`CsFast`, `CsFallback`, `GfxFast`, `GfxFallback`,
//! `AsCs`, and Hito 5B `GfxTier0`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::crc32::{crc32_ieee, crc32_update};
use crate::hash::{fnv1a64, mix64};

pub const MAGIC: u32 = 0x4350_484D; // "MHPC" LE
pub const VERSION: u16 = 2;
pub const HEADER_SIZE: u32 = 64;
pub const ENTRY_SIZE: u32 = 48;
pub const MAX_ENTRIES: u32 = 4096;
pub const MAX_BLOB_BYTES: u32 = 16 << 20; // 16 MiB
pub const MAX_FILE_BYTES: u32 = 256 << 20; // 256 MiB

pub const HEADER_CRC_OFFSET: usize = 48;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PsoStage {
    CsFast = 0,
    CsFallback = 1,
    GfxFast = 2,
    GfxFallback = 3,
    AsCs = 4,
    /// Tier-0 direct pull-VS graphics stage (MS -> Pull-VS without compute/scratch).
    GfxTier0 = 5,
}

impl PsoStage {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::CsFast),
            1 => Some(Self::CsFallback),
            2 => Some(Self::GfxFast),
            3 => Some(Self::GfxFallback),
            4 => Some(Self::AsCs),
            5 => Some(Self::GfxTier0),
            _ => None,
        }
    }
}

#[inline]
pub const fn is_valid_stage(stage: u32) -> bool {
    stage <= PsoStage::GfxTier0 as u32
}

/// Returns `true` for pointer-free POD graphics pipeline state subobject types
/// (`D3D12_PIPELINE_STATE_SUBOBJECT_TYPE`) safe to serialize in `gfx_state.bin`.
#[inline]
pub const fn is_safe_pod_gfx_subobject(subobj_type: u32) -> bool {
    matches!(
        subobj_type,
        8 | 9 | 10 | 11 | 13 | 15 | 16 | 17 | 18 | 20 | 21 | 26 | 27 | 28
    )
}

/// Deterministic 64-bit auxiliary hash for `GfxFast`/`GfxFallback` cache entries.
///
/// Mirrors `mh::pso_cache::ComputeGfxAuxHash`: FNV-1a 64 with length prefixes
/// in little-endian followed by the SplitMix64 finalizer.
pub fn compute_gfx_aux_hash(pod_state: &[u8], ps_bytes: &[u8]) -> u64 {
    let _ = fnv1a64; // keep shared helper referenced conceptually
    const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

    let mut h = FNV_OFFSET;
    for b in (pod_state.len() as u64).to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in pod_state {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for b in (ps_bytes.len() as u64).to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in ps_bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    mix64(h)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PsoCacheHeader {
    pub magic: u32,
    pub version: u16,
    pub header_size: u16,
    pub entry_count: u32,
    pub entry_size: u32,
    pub adapter_luid: u64,
    pub driver_version: u64,
    pub flags: u32,
    pub reserved0: u32,
    pub total_size: u64,
    pub crc32: u32,
    pub reserved: [u32; 3],
}

impl PsoCacheHeader {
    pub fn to_le_bytes(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.header_size.to_le_bytes());
        b[8..12].copy_from_slice(&self.entry_count.to_le_bytes());
        b[12..16].copy_from_slice(&self.entry_size.to_le_bytes());
        b[16..24].copy_from_slice(&self.adapter_luid.to_le_bytes());
        b[24..32].copy_from_slice(&self.driver_version.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.reserved0.to_le_bytes());
        b[40..48].copy_from_slice(&self.total_size.to_le_bytes());
        b[48..52].copy_from_slice(&self.crc32.to_le_bytes());
        b[52..56].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[56..60].copy_from_slice(&self.reserved[1].to_le_bytes());
        b[60..64].copy_from_slice(&self.reserved[2].to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: &[u8; 64]) -> Self {
        Self {
            magic: read_u32(b, 0),
            version: read_u16(b, 4),
            header_size: read_u16(b, 6),
            entry_count: read_u32(b, 8),
            entry_size: read_u32(b, 12),
            adapter_luid: read_u64(b, 16),
            driver_version: read_u64(b, 24),
            flags: read_u32(b, 32),
            reserved0: read_u32(b, 36),
            total_size: read_u64(b, 40),
            crc32: read_u32(b, 48),
            reserved: [read_u32(b, 52), read_u32(b, 56), read_u32(b, 60)],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsoCacheEntry {
    pub layout_hash: u64,
    pub bundle_crc32: u32,
    pub stage: PsoStage,
    pub aux_hash: u64,
    pub blob: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsoCacheFile {
    pub adapter_luid: u64,
    pub driver_version: u64,
    pub entries: Vec<PsoCacheEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsoCacheError(pub String);

impl fmt::Display for PsoCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PsoCacheError {}

#[derive(Clone, Copy, Debug)]
struct RawEntry {
    layout_hash: u64,
    bundle_crc32: u32,
    stage: u32,
    blob_offset: u32,
    blob_size: u32,
    blob_crc32: u32,
    reserved0: u32,
    aux_hash: u64,
    reserved: [u32; 2],
}

impl RawEntry {
    fn to_le_bytes(self) -> [u8; 48] {
        let mut b = [0u8; 48];
        b[0..8].copy_from_slice(&self.layout_hash.to_le_bytes());
        b[8..12].copy_from_slice(&self.bundle_crc32.to_le_bytes());
        b[12..16].copy_from_slice(&self.stage.to_le_bytes());
        b[16..20].copy_from_slice(&self.blob_offset.to_le_bytes());
        b[20..24].copy_from_slice(&self.blob_size.to_le_bytes());
        b[24..28].copy_from_slice(&self.blob_crc32.to_le_bytes());
        b[28..32].copy_from_slice(&self.reserved0.to_le_bytes());
        b[32..40].copy_from_slice(&self.aux_hash.to_le_bytes());
        b[40..44].copy_from_slice(&self.reserved[0].to_le_bytes());
        b[44..48].copy_from_slice(&self.reserved[1].to_le_bytes());
        b
    }

    fn from_le_bytes(b: &[u8; 48]) -> Self {
        Self {
            layout_hash: read_u64(b, 0),
            bundle_crc32: read_u32(b, 8),
            stage: read_u32(b, 12),
            blob_offset: read_u32(b, 16),
            blob_size: read_u32(b, 20),
            blob_crc32: read_u32(b, 24),
            reserved0: read_u32(b, 28),
            aux_hash: read_u64(b, 32),
            reserved: [read_u32(b, 40), read_u32(b, 44)],
        }
    }
}

impl PsoCacheFile {
    /// Parses and validates a `pso_cache.bin` v2 buffer.
    pub fn from_bytes(data: &[u8]) -> Result<Self, PsoCacheError> {
        let err = |msg: &str| Err(PsoCacheError(msg.to_string()));
        let len = data.len() as u64;
        if len < u64::from(HEADER_SIZE) {
            return err("file too small");
        }
        if len > u64::from(MAX_FILE_BYTES) {
            return err("file too large");
        }

        let hdr_arr: &[u8; 64] = data[..64]
            .try_into()
            .map_err(|_| PsoCacheError("file too small".to_string()))?;
        let h = PsoCacheHeader::from_le_bytes(hdr_arr);

        if h.magic != MAGIC {
            return err("bad magic");
        }
        if h.version != VERSION {
            return err("unsupported version");
        }
        if h.header_size != HEADER_SIZE as u16 {
            return err("bad header_size");
        }
        if h.entry_size != ENTRY_SIZE {
            return err("bad entry_size");
        }
        if h.flags != 0 || h.reserved0 != 0 || h.reserved != [0, 0, 0] {
            return err("bad header reserved fields");
        }
        if h.entry_count > MAX_ENTRIES {
            return err("too many entries");
        }
        if h.total_size > u64::from(MAX_FILE_BYTES) {
            return err("file too large");
        }
        if h.total_size != len {
            return err("total_size mismatch");
        }
        if (h.total_size & 7) != 0 {
            return err("total_size unaligned");
        }

        let table_end = u64::from(HEADER_SIZE) + u64::from(h.entry_count) * u64::from(ENTRY_SIZE);
        if table_end > len {
            return err("entry table out of range");
        }

        // Global CRC with crc32 field @48 zeroed.
        let mut crc_state = 0xFFFF_FFFFu32;
        crc_state = crc32_update(crc_state, &data[..HEADER_CRC_OFFSET]);
        crc_state = crc32_update(crc_state, &[0u8; 4]);
        crc_state = crc32_update(crc_state, &data[HEADER_CRC_OFFSET + 4..]);
        if (crc_state ^ 0xFFFF_FFFF) != h.crc32 {
            return err("global crc mismatch");
        }

        let mut raw_entries = Vec::with_capacity(h.entry_count as usize);
        for i in 0..h.entry_count {
            let off = HEADER_SIZE as usize + (i as usize) * (ENTRY_SIZE as usize);
            let arr: &[u8; 48] = data[off..off + 48]
                .try_into()
                .map_err(|_| PsoCacheError("entry table out of range".to_string()))?;
            let e = RawEntry::from_le_bytes(arr);
            if e.reserved0 != 0 || e.reserved != [0, 0] {
                return err("bad entry reserved fields");
            }
            if !is_valid_stage(e.stage) {
                return err("bad stage");
            }
            if e.blob_size == 0 || e.blob_size > MAX_BLOB_BYTES {
                return err("bad blob size");
            }
            if (e.blob_offset & 7) != 0 {
                return err("blob offset unaligned");
            }
            if u64::from(e.blob_offset) < table_end {
                return err("blob overlaps entry table");
            }
            if u64::from(e.blob_offset) + u64::from(e.blob_size) > len {
                return err("blob out of range");
            }
            raw_entries.push(e);
        }

        // Verify blobs are contiguous, 8-byte aligned, and zero-padded.
        let mut order: Vec<usize> = (0..raw_entries.len()).collect();
        order.sort_by_key(|&i| raw_entries[i].blob_offset);
        let mut expected = table_end;
        for idx in order {
            let e = raw_entries[idx];
            if u64::from(e.blob_offset) != expected {
                return err("blobs not contiguous");
            }
            let blob_end = u64::from(e.blob_offset) + u64::from(e.blob_size);
            let aligned_end = (blob_end + 7) & !7;
            if aligned_end > len {
                return err("blob padding out of range");
            }
            if data[blob_end as usize..aligned_end as usize]
                .iter()
                .any(|&b| b != 0)
            {
                return err("padding not zero");
            }
            expected = aligned_end;
        }
        if expected != len {
            return err("trailing bytes after blobs");
        }

        let mut entries = Vec::with_capacity(raw_entries.len());
        for e in raw_entries {
            let src = &data[e.blob_offset as usize..(e.blob_offset + e.blob_size) as usize];
            if crc32_ieee(src) != e.blob_crc32 {
                return err("blob crc mismatch");
            }
            let stage = PsoStage::from_u32(e.stage)
                .ok_or_else(|| PsoCacheError("bad stage".to_string()))?;
            entries.push(PsoCacheEntry {
                layout_hash: e.layout_hash,
                bundle_crc32: e.bundle_crc32,
                stage,
                aux_hash: e.aux_hash,
                blob: src.to_vec(),
            });
        }

        Ok(Self {
            adapter_luid: h.adapter_luid,
            driver_version: h.driver_version,
            entries,
        })
    }

    /// Validates, deduplicates (last wins), deterministically sorts by
    /// `(layout_hash, stage, bundle_crc32, aux_hash)`, and serializes to v2 bytes.
    pub fn to_bytes(
        adapter_luid: u64,
        driver_version: u64,
        entries: Vec<PsoCacheEntry>,
    ) -> Result<Vec<u8>, PsoCacheError> {
        let err = |msg: &str| Err(PsoCacheError(msg.to_string()));
        if entries.len() > MAX_ENTRIES as usize {
            return err("too many entries");
        }
        for e in &entries {
            if e.blob.is_empty() {
                return err("empty blob");
            }
            if e.blob.len() > MAX_BLOB_BYTES as usize {
                return err("blob too large");
            }
        }

        // Deduplicate: last wins, sorted deterministically by key.
        let mut dedup: BTreeMap<(u64, u32, u32, u64), PsoCacheEntry> = BTreeMap::new();
        for e in entries {
            let key = (e.layout_hash, e.stage as u32, e.bundle_crc32, e.aux_hash);
            dedup.insert(key, e);
        }

        let sorted: Vec<PsoCacheEntry> = dedup.into_values().collect();
        let count = sorted.len() as u32;
        let table_end = u64::from(HEADER_SIZE) + u64::from(count) * u64::from(ENTRY_SIZE);
        let mut offset = table_end;
        let mut raw_entries = Vec::with_capacity(sorted.len());

        for e in &sorted {
            let sz = e.blob.len() as u64;
            if offset > u64::from(MAX_FILE_BYTES) || offset + sz > u64::from(MAX_FILE_BYTES) {
                return err("file too large");
            }
            raw_entries.push(RawEntry {
                layout_hash: e.layout_hash,
                bundle_crc32: e.bundle_crc32,
                stage: e.stage as u32,
                blob_offset: offset as u32,
                blob_size: sz as u32,
                blob_crc32: crc32_ieee(&e.blob),
                reserved0: 0,
                aux_hash: e.aux_hash,
                reserved: [0, 0],
            });
            offset += sz;
            let pad = (8 - (offset & 7)) & 7;
            offset += pad;
        }
        if offset > u64::from(MAX_FILE_BYTES) {
            return err("file too large");
        }

        let header = PsoCacheHeader {
            magic: MAGIC,
            version: VERSION,
            header_size: HEADER_SIZE as u16,
            entry_count: count,
            entry_size: ENTRY_SIZE,
            adapter_luid,
            driver_version,
            flags: 0,
            reserved0: 0,
            total_size: offset,
            crc32: 0,
            reserved: [0, 0, 0],
        };

        let mut out = Vec::with_capacity(offset as usize);
        out.extend_from_slice(&header.to_le_bytes());
        for re in raw_entries {
            out.extend_from_slice(&re.to_le_bytes());
        }
        for e in &sorted {
            out.extend_from_slice(&e.blob);
            let pad = (8 - (e.blob.len() & 7)) & 7;
            out.extend_from_slice(&[0u8; 8][..pad]);
        }

        let mut crc_state = crc32_update(0xFFFF_FFFF, &out[..HEADER_CRC_OFFSET]);
        crc_state = crc32_update(crc_state, &[0u8; 4]);
        crc_state = crc32_update(crc_state, &out[HEADER_CRC_OFFSET + 4..]);
        let crc = crc_state ^ 0xFFFF_FFFF;
        out[HEADER_CRC_OFFSET..HEADER_CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Loads and validates a `pso_cache.bin` v2 file from disk.
    pub fn load_file(path: &Path) -> Result<Self, PsoCacheError> {
        let meta = fs::metadata(path).map_err(|_| PsoCacheError("open failed".to_string()))?;
        if meta.len() > u64::from(MAX_FILE_BYTES) {
            return Err(PsoCacheError("file too large".to_string()));
        }
        let bytes = fs::read(path).map_err(|_| PsoCacheError("open failed".to_string()))?;
        Self::from_bytes(&bytes)
    }

    /// Atomically writes `pso_cache.bin` v2 to disk via a temporary sibling file.
    pub fn save_file(
        path: &Path,
        adapter_luid: u64,
        driver_version: u64,
        entries: Vec<PsoCacheEntry>,
    ) -> Result<(), PsoCacheError> {
        let bytes = Self::to_bytes(adapter_luid, driver_version, entries)?;
        write_atomic(path, &bytes).map_err(PsoCacheError)
    }

    /// Linear lookup by full cache key (matches `FindPsoCacheEntry`).
    pub fn find_entry(
        &self,
        layout_hash: u64,
        bundle_crc32: u32,
        stage: PsoStage,
        aux_hash: u64,
    ) -> Option<&PsoCacheEntry> {
        self.entries.iter().find(|e| {
            e.layout_hash == layout_hash
                && e.bundle_crc32 == bundle_crc32
                && e.stage == stage
                && e.aux_hash == aux_hash
        })
    }
}

/// Computes the default `pso_cache.bin` path relative to `cache_root`.
///
/// Mirrors `mh::pso_cache::DefaultPsoCachePath`.
pub fn default_pso_cache_path(cache_root: &str) -> String {
    if cache_root.is_empty() {
        return "pso_cache.bin".to_string();
    }
    let mut s = cache_root.to_string();
    while s.len() > 1 && (s.ends_with('\\') || s.ends_with('/')) {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    let pos = s.rfind(['\\', '/']);
    let last = match pos {
        Some(p) => &s[p + 1..],
        None => s.as_str(),
    };
    if !last.eq_ignore_ascii_case("translated") {
        if s.ends_with('\\') || s.ends_with('/') {
            return format!("{s}pso_cache.bin");
        }
        return format!("{s}\\pso_cache.bin");
    }
    let Some(p) = pos else {
        return "pso_cache.bin".to_string();
    };
    let parent = if p == 0 { &s[..1] } else { &s[..p] };
    if parent.is_empty() {
        return "pso_cache.bin".to_string();
    }
    if parent.ends_with('\\') || parent.ends_with('/') {
        format!("{parent}pso_cache.bin")
    } else {
        format!("{parent}\\pso_cache.bin")
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|_| "create parent directory failed".to_string())?;
        }
    }
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{pid}.{nanos}.{seq}"));
    let tmp_path = PathBuf::from(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("write failed".to_string());
    }
    if fs::rename(&tmp_path, path).is_err() {
        // On Windows, rename over an existing file may fail in older std paths; remove + retry.
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        if fs::rename(&tmp_path, path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return Err("atomic replace failed".to_string());
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gfx_tier0_stage_is_valid() {
        assert_eq!(PsoStage::from_u32(5), Some(PsoStage::GfxTier0));
        assert_eq!(PsoStage::GfxTier0 as u32, 5);
        assert!(is_valid_stage(0));
        assert!(is_valid_stage(5));
        assert!(!is_valid_stage(6));
    }
}

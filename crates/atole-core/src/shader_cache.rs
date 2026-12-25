//! Versioned on-disk shader cache.
//!
//! Compiled pipelines/DXIL are stored in `<cache_dir>/atole_shaders.bin`
//! (gitignored `cache/` by default, always outside the source tree). Every
//! entry is addressed by a composite key so that changing the shader hash,
//! shader stage, driver fingerprint, Agility SDK release, or ATOLE runtime
//! flags (AMD/No-DXR switches, guardrails, postfx) produces an automatic miss
//! instead of silently serving an incompatible pipeline.
//!
//! The file layout is little-endian and integrity-checked end to end:
//!
//! ```text
//! header:  magic "ATSHCACHE\0" (10 bytes) | format version u32 (= 1) | entry count u32
//! entry*:  key digest [32]
//!          canonical key length u32 | canonical key bytes
//!          stage u8
//!          payload length u32 | payload bytes
//!          payload BLAKE3 digest [32]
//! trailer: BLAKE3 digest [32] over the whole file up to this trailer
//! ```
//!
//! A corrupt file or unknown format version never aborts startup: the cache
//! opens empty with [`ShaderCache::file_corrupt`] set and subsequent writes
//! rewrite a valid file atomically (temporary file + rename).
//!
//! Once the serialized cache grows beyond `JOURNAL_THRESHOLD_BYTES`, new or
//! replaced entries are appended to an auxiliary journal
//! (`<cache>.journal`) instead of rewriting the whole main file. The journal
//! header is `ATSHJRNL\0` + format version u32 (= 1), followed by records with
//! exactly the same layout as a v1 file entry:
//!
//! ```text
//! record*: key digest [32]
//!          canonical key length u32 | canonical key bytes
//!          stage u8
//!          payload length u32 | payload bytes
//!          payload BLAKE3 digest [32]
//! ```
//!
//! The journal is replayed after the main file on open (later records win); a
//! trailing incomplete record left by a crash is ignored, while a complete
//! record with an invalid digest is discarded and counted in
//! `corrupt_entries`. When the journal reaches its compaction threshold it is
//! folded back into the main file atomically during open.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::agility;
use crate::config::Config;
use crate::policy::{self, PolicyError};

/// File name created inside the configured cache directory.
pub const CACHE_FILE_NAME: &str = "atole_shaders.bin";

/// On-disk format version written in the header.
pub const CACHE_FORMAT_VERSION: u32 = 1;

/// Largest single shader payload accepted (64 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Largest cache file accepted (1 GiB). Larger files are treated as corrupt.
pub const MAX_CACHE_FILE_BYTES: usize = 1024 * 1024 * 1024;

/// Largest serialized canonical key accepted (64 KiB).
const MAX_KEY_BYTES: usize = 64 * 1024;

const CACHE_MAGIC: &[u8] = b"ATSHCACHE\0";
const HEADER_LEN: usize = 10 + 4 + 4;
const TRAILER_LEN: usize = 32;
/// Smallest possible serialized entry: key digest (32) + key length (4) +
/// stage (1) + payload length (4) + payload digest (32); canonical key has at
/// least one byte.
const MIN_ENTRY_LEN: usize = 32 + 4 + 1 + 4 + 32;

/// Suffix appended to the main cache file name for the append-only journal.
const JOURNAL_FILE_SUFFIX: &str = ".journal";
/// Magic bytes at the start of the journal file.
const JOURNAL_MAGIC: &[u8] = b"ATSHJRNL\0";
/// On-disk format version written in the journal header.
const JOURNAL_FORMAT_VERSION: u32 = 1;
const JOURNAL_HEADER_LEN: usize = JOURNAL_MAGIC.len() + 4;

/// Serialized cache size above which writes switch from a full atomic rewrite
/// of the main file to appending single-entry records to the journal.
const JOURNAL_THRESHOLD_BYTES: usize = 8 * 1024 * 1024;
/// Journal size at or above which the next open folds it into the main file.
const COMPACT_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
/// Journal record count at or above which the next open folds it into the
/// main file.
const COMPACT_JOURNAL_RECORDS: usize = 256;

const KEY_DOMAIN: &[u8] = b"atole-shader-key-v1\0";
const HASH_TAG: &[u8] = b"shader_hash\0";
const STAGE_TAG: &[u8] = b"stage\0";
const DRIVER_TAG: &[u8] = b"driver_version\0";
const AGILITY_TAG: &[u8] = b"agility_version\0";
const FLAGS_TAG: &[u8] = b"atole_flags\0";

const FLAGS_DOMAIN: &[u8] = b"atole-flags-v1\0";

#[derive(Debug)]
pub enum ShaderCacheError {
    Policy(PolicyError),
    Io { path: PathBuf, message: String },
    PayloadTooLarge { len: usize, max: usize },
    CacheTooLarge { len: usize, max: usize },
}

impl fmt::Display for ShaderCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(err) => write!(f, "shader cache path rejected by policy: {err}"),
            Self::Io { path, message } => {
                write!(f, "shader cache I/O error at {}: {message}", path.display())
            }
            Self::PayloadTooLarge { len, max } => {
                write!(f, "shader cache payload too large: {len} bytes (max {max})")
            }
            Self::CacheTooLarge { len, max } => {
                write!(f, "shader cache file too large: {len} bytes (max {max})")
            }
        }
    }
}

impl std::error::Error for ShaderCacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Policy(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PolicyError> for ShaderCacheError {
    fn from(err: PolicyError) -> Self {
        Self::Policy(err)
    }
}

/// Composite cache key: all fields must match for a hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaderCacheKey {
    /// Digest of the source shader / replacement input (BLAKE3).
    pub shader_hash: [u8; 32],
    /// Shader stage discriminator chosen by the caller (VS/PS/CS/MS/...).
    pub stage: u8,
    /// Driver/adapter fingerprint obtained from the host GPU probe.
    pub driver_version: u64,
    /// Agility SDK release, e.g. `1.620.2/620`.
    pub agility_version: String,
    /// Digest of the active ATOLE flags (see [`compute_flags_digest`]).
    pub atole_flags: [u8; 32],
}

impl ShaderCacheKey {
    pub fn new(
        shader_hash: [u8; 32],
        stage: u8,
        driver_version: u64,
        agility_version: impl Into<String>,
        atole_flags: [u8; 32],
    ) -> Self {
        Self {
            shader_hash,
            stage,
            driver_version,
            agility_version: agility_version.into(),
            atole_flags,
        }
    }

    /// Explicit, unambiguous serialization with domain tags and lengths.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            KEY_DOMAIN.len()
                + HASH_TAG.len()
                + 32
                + STAGE_TAG.len()
                + 1
                + DRIVER_TAG.len()
                + 8
                + AGILITY_TAG.len()
                + 8
                + self.agility_version.len()
                + FLAGS_TAG.len()
                + 32,
        );
        out.extend_from_slice(KEY_DOMAIN);
        out.extend_from_slice(HASH_TAG);
        out.extend_from_slice(&self.shader_hash);
        out.extend_from_slice(STAGE_TAG);
        out.push(self.stage);
        out.extend_from_slice(DRIVER_TAG);
        out.extend_from_slice(&self.driver_version.to_le_bytes());
        out.extend_from_slice(AGILITY_TAG);
        out.extend_from_slice(&(self.agility_version.len() as u64).to_le_bytes());
        out.extend_from_slice(self.agility_version.as_bytes());
        out.extend_from_slice(FLAGS_TAG);
        out.extend_from_slice(&self.atole_flags);
        out
    }

    /// BLAKE3 digest of [`Self::canonical_bytes`].
    pub fn key_digest(&self) -> [u8; 32] {
        *blake3::hash(&self.canonical_bytes()).as_bytes()
    }
}

/// Returns the pinned Agility SDK version string stored in cache keys.
pub fn current_agility_version() -> String {
    format!("{}/{}", agility::AGILITY_SDK_RELEASE, agility::AGILITY_SDK_VERSION)
}

/// Digest of runtime flags for [`ShaderCacheKey::atole_flags`].
///
/// Parts are hashed in the given (canonical) order, NUL-separated and length
/// prefixed so different part boundaries and orders produce different
/// digests, including for empty parts.
pub fn compute_flags_digest(parts: &[&str]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(FLAGS_DOMAIN);
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    *hasher.finalize().as_bytes()
}

#[derive(Debug)]
struct CacheEntry {
    key: ShaderCacheKey,
    key_digest: [u8; 32],
    payload: Vec<u8>,
    payload_digest: [u8; 32],
}

#[derive(Debug, Clone, Copy)]
struct CacheLimits {
    journal_threshold_bytes: usize,
    compact_journal_bytes: usize,
    compact_journal_records: usize,
    max_cache_bytes: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            journal_threshold_bytes: JOURNAL_THRESHOLD_BYTES,
            compact_journal_bytes: COMPACT_JOURNAL_BYTES,
            compact_journal_records: COMPACT_JOURNAL_RECORDS,
            max_cache_bytes: MAX_CACHE_FILE_BYTES,
        }
    }
}

fn journal_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(JOURNAL_FILE_SUFFIX);
    PathBuf::from(name)
}

/// Length of the canonical key serialization without allocating it.
fn canonical_key_len(key: &ShaderCacheKey) -> usize {
    KEY_DOMAIN.len()
        + HASH_TAG.len()
        + 32
        + STAGE_TAG.len()
        + 1
        + DRIVER_TAG.len()
        + 8
        + AGILITY_TAG.len()
        + 8
        + key.agility_version.len()
        + FLAGS_TAG.len()
        + 32
}

/// Exact serialized length of one v1 entry record.
fn entry_record_len(entry: &CacheEntry) -> usize {
    32 + 4 + canonical_key_len(&entry.key) + 1 + 4 + entry.payload.len() + 32
}

/// Exact serialized size of a full v1 cache file holding `entries`.
fn estimated_file_bytes(entries: &BTreeMap<[u8; 32], CacheEntry>) -> usize {
    let mut total = HEADER_LEN + TRAILER_LEN;
    for entry in entries.values() {
        total = total.saturating_add(entry_record_len(entry));
    }
    total
}

/// Versioned, integrity-checked on-disk shader cache.
#[derive(Debug)]
pub struct ShaderCache {
    path: PathBuf,
    entries: BTreeMap<[u8; 32], CacheEntry>,
    hits: u64,
    misses: u64,
    corrupt_entries: u64,
    corrupt_file: bool,
    /// True when the main file was missing or corrupt on open and must be
    /// rewritten in full before journal appends are allowed.
    needs_main_rewrite: bool,
    /// True when new entries are appended to the journal instead of rewriting
    /// the whole main file.
    journal_mode: bool,
    journal_threshold_bytes: usize,
    compact_journal_bytes: usize,
    compact_journal_records: usize,
    max_cache_bytes: usize,
}

impl ShaderCache {
    /// Opens (or starts) the cache at `path`.
    ///
    /// The path must be outside the source tree per
    /// [`policy::ensure_outside_repo`]. Missing files open empty; corrupt or
    /// incompatible files also open empty with [`Self::file_corrupt`] set so
    /// startup is never blocked. The file is rewritten on the next write.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, ShaderCacheError> {
        Self::open_with_limits(path.into(), CacheLimits::default())
    }

    fn open_with_limits(
        path: impl Into<PathBuf>,
        limits: CacheLimits,
    ) -> Result<Self, ShaderCacheError> {
        let path = path.into();
        policy::ensure_outside_repo(&path).map_err(ShaderCacheError::Policy)?;
        let journal_path = journal_path_for(&path);
        policy::ensure_outside_repo(&journal_path).map_err(ShaderCacheError::Policy)?;

        let mut cache = Self {
            path,
            entries: BTreeMap::new(),
            hits: 0,
            misses: 0,
            corrupt_entries: 0,
            corrupt_file: false,
            needs_main_rewrite: false,
            journal_mode: false,
            journal_threshold_bytes: limits.journal_threshold_bytes,
            compact_journal_bytes: limits.compact_journal_bytes,
            compact_journal_records: limits.compact_journal_records,
            max_cache_bytes: limits.max_cache_bytes,
        };

        let mut main_valid = false;
        match std::fs::metadata(&cache.path) {
            Ok(meta) => {
                if meta.len() > MAX_CACHE_FILE_BYTES as u64 {
                    cache.corrupt_file = true;
                    cache.corrupt_entries = 1;
                    cache.needs_main_rewrite = true;
                } else {
                    let bytes =
                        std::fs::read(&cache.path).map_err(|err| io_error(&cache.path, err))?;
                    match parse_cache_file(&bytes) {
                        Some(parsed) => {
                            cache.entries = parsed.entries;
                            cache.corrupt_entries = parsed.rejected;
                            main_valid = true;
                        }
                        None => {
                            cache.entries.clear();
                            cache.corrupt_file = true;
                            cache.corrupt_entries = 1;
                            cache.needs_main_rewrite = true;
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                cache.needs_main_rewrite = true;
            }
            Err(err) => return Err(io_error(&cache.path, err)),
        }

        let mut journal_records = 0u64;
        let mut journal_bytes_len = 0usize;
        match std::fs::metadata(&journal_path) {
            Ok(meta) => {
                if meta.len() > MAX_CACHE_FILE_BYTES as u64 {
                    cache.corrupt_entries += 1;
                    truncate_journal_file(&journal_path, 0)?;
                } else {
                    journal_bytes_len = meta.len() as usize;
                    if meta.len() > 0 {
                        let bytes = std::fs::read(&journal_path)
                            .map_err(|err| io_error(&journal_path, err))?;
                        let parsed = parse_journal(&bytes, &mut cache.entries);
                        cache.corrupt_entries += parsed.rejected;
                        if bytes.len() >= JOURNAL_HEADER_LEN && !parsed.header_valid {
                            cache.corrupt_entries += 1;
                        }
                        journal_records = parsed.records;
                        if parsed.valid_len < bytes.len() {
                            truncate_journal_file(&journal_path, parsed.valid_len as u64)?;
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(&journal_path, err)),
        }

        let estimated = estimated_file_bytes(&cache.entries);
        let should_compact = main_valid
            && journal_records > 0
            && (journal_bytes_len >= cache.compact_journal_bytes
                || journal_records >= cache.compact_journal_records as u64);
        if should_compact {
            let bytes = serialize_file(&cache.entries)?;
            write_atomic(&cache.path, &bytes)?;
            remove_journal_if_exists(&journal_path)?;
            cache.needs_main_rewrite = false;
            cache.journal_mode = estimated > cache.journal_threshold_bytes;
        } else {
            cache.journal_mode =
                main_valid && !cache.needs_main_rewrite && estimated > cache.journal_threshold_bytes;
        }
        Ok(cache)
    }

    /// Opens `<cache_dir>/atole_shaders.bin` using [`Config::load`].
    ///
    /// The default cache directory lives outside the repository (`cache/` is
    /// gitignored locally).
    pub fn open_default() -> Result<Self, ShaderCacheError> {
        let config = Config::load().map_err(|err| ShaderCacheError::Io {
            path: PathBuf::from("ATOLE_CACHE_DIR"),
            message: err.to_string(),
        })?;
        Self::open(config.cache_dir.join(CACHE_FILE_NAME))
    }

    /// Looks up `key`; validates the stored payload digest before returning.
    ///
    /// A corrupt payload is discarded, counted in [`Self::corrupt_entries`],
    /// and reported as a miss (`None`).
    pub fn get(&mut self, key: &ShaderCacheKey) -> Option<Vec<u8>> {
        let digest = key.key_digest();
        enum Lookup {
            Hit(Vec<u8>),
            Corrupt,
            Miss,
        }
        let outcome = match self.entries.get(&digest) {
            Some(entry) if entry.key == *key && entry.key_digest == digest => {
                if blake3::hash(&entry.payload).as_bytes() == &entry.payload_digest {
                    Lookup::Hit(entry.payload.clone())
                } else {
                    Lookup::Corrupt
                }
            }
            _ => Lookup::Miss,
        };
        match outcome {
            Lookup::Hit(payload) => {
                self.hits += 1;
                Some(payload)
            }
            Lookup::Corrupt => {
                self.entries.remove(&digest);
                self.corrupt_entries += 1;
                self.misses += 1;
                None
            }
            Lookup::Miss => {
                self.misses += 1;
                None
            }
        }
    }

    /// Inserts or replaces `key` and persists it.
    ///
    /// Small caches rewrite the whole cache file atomically; larger caches
    /// append a single self-verifying record to the journal. On write failure
    /// the in-memory map is left unchanged (or rolled back) and temporary
    /// files are removed.
    pub fn put(&mut self, key: ShaderCacheKey, payload: &[u8]) -> Result<(), ShaderCacheError> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(ShaderCacheError::PayloadTooLarge {
                len: payload.len(),
                max: MAX_PAYLOAD_BYTES,
            });
        }
        let key_bytes = key.canonical_bytes();
        let digest = *blake3::hash(&key_bytes).as_bytes();
        let entry = CacheEntry {
            key,
            key_digest: digest,
            payload: payload.to_vec(),
            payload_digest: *blake3::hash(payload).as_bytes(),
        };

        let old_len = self
            .entries
            .get(&digest)
            .map(entry_record_len)
            .unwrap_or(0);
        let total = estimated_file_bytes(&self.entries)
            .saturating_sub(old_len)
            .saturating_add(entry_record_len(&entry));
        if total > self.max_cache_bytes {
            return Err(ShaderCacheError::CacheTooLarge {
                len: total,
                max: self.max_cache_bytes,
            });
        }

        if self.journal_mode {
            self.append_journal_record(&entry, &key_bytes)?;
            self.entries.insert(digest, entry);
            return Ok(());
        }

        let previous = self.entries.insert(digest, entry);
        let persist_result = match serialize_file(&self.entries) {
            Ok(bytes) => remove_journal_if_exists(&journal_path_for(&self.path))
                .and_then(|()| write_atomic(&self.path, &bytes)),
            Err(err) => Err(err),
        };
        if let Err(err) = persist_result {
            match previous {
                Some(entry) => {
                    self.entries.insert(digest, entry);
                }
                None => {
                    self.entries.remove(&digest);
                }
            }
            return Err(err);
        }
        self.needs_main_rewrite = false;
        self.journal_mode = total > self.journal_threshold_bytes;
        Ok(())
    }

    /// Drops every entry, atomically persists an empty valid cache file and
    /// removes the journal.
    pub fn invalidate_all(&mut self) -> Result<(), ShaderCacheError> {
        let empty = BTreeMap::new();
        let bytes = serialize_file(&empty)?;
        // Clear the journal before replacing the main file: a crash between
        // the two must not leave an old journal that replays entries on top of
        // (or after) the invalidated main file.
        remove_journal_if_exists(&journal_path_for(&self.path))?;
        write_atomic(&self.path, &bytes)?;
        self.entries.clear();
        self.needs_main_rewrite = false;
        self.journal_mode = false;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn hits(&self) -> u64 {
        self.hits
    }

    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// Number of entries rejected or discarded for failed integrity checks.
    pub fn corrupt_entries(&self) -> u64 {
        self.corrupt_entries
    }

    /// True when the file on disk had a bad magic/version/trailer/structure
    /// and was ignored on open.
    pub fn file_corrupt(&self) -> bool {
        self.corrupt_file
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append_journal_record(
        &self,
        entry: &CacheEntry,
        key_bytes: &[u8],
    ) -> Result<(), ShaderCacheError> {
        let journal_path = journal_path_for(&self.path);
        policy::ensure_outside_repo(&journal_path).map_err(ShaderCacheError::Policy)?;
        if let Some(parent) = journal_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
            }
        }
        let mut record = Vec::with_capacity(entry_record_len(entry));
        let key_len = u32::try_from(key_bytes.len()).map_err(|_| {
            ShaderCacheError::CacheTooLarge {
                len: key_bytes.len(),
                max: self.max_cache_bytes,
            }
        })?;
        let payload_len = u32::try_from(entry.payload.len()).map_err(|_| {
            ShaderCacheError::CacheTooLarge {
                len: entry.payload.len(),
                max: self.max_cache_bytes,
            }
        })?;
        record.extend_from_slice(&entry.key_digest);
        record.extend_from_slice(&key_len.to_le_bytes());
        record.extend_from_slice(key_bytes);
        record.push(entry.key.stage);
        record.extend_from_slice(&payload_len.to_le_bytes());
        record.extend_from_slice(&entry.payload);
        record.extend_from_slice(&entry.payload_digest);

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&journal_path)
            .map_err(|err| io_error(&journal_path, err))?;
        let header = journal_header_bytes();
        let len = file
            .metadata()
            .map_err(|err| io_error(&journal_path, err))?
            .len();
        let header_ok = if len < header.len() as u64 {
            false
        } else {
            let mut existing = [0u8; JOURNAL_HEADER_LEN];
            file.seek(SeekFrom::Start(0))
                .map_err(|err| io_error(&journal_path, err))?;
            file.read_exact(&mut existing)
                .map_err(|err| io_error(&journal_path, err))?;
            existing == header
        };
        let base_len = if header_ok {
            usize::try_from(len).unwrap_or(usize::MAX)
        } else {
            header.len()
        };
        let new_journal_len = base_len.saturating_add(record.len());
        if new_journal_len > self.max_cache_bytes {
            return Err(ShaderCacheError::CacheTooLarge {
                len: new_journal_len,
                max: self.max_cache_bytes,
            });
        }
        if !header_ok {
            file.set_len(0)
                .map_err(|err| io_error(&journal_path, err))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|err| io_error(&journal_path, err))?;
            file.write_all(&header)
                .map_err(|err| io_error(&journal_path, err))?;
        } else {
            file.seek(SeekFrom::End(0))
                .map_err(|err| io_error(&journal_path, err))?;
        }
        let write_result = (|| -> io::Result<()> {
            file.write_all(&record)?;
            file.flush()?;
            file.sync_data()?;
            Ok(())
        })();
        if let Err(err) = write_result {
            // Leave the journal at the last complete boundary so a retry does
            // not append after a torn record.
            let _ = file.set_len(base_len as u64);
            return Err(io_error(&journal_path, err));
        }
        Ok(())
    }
}

fn journal_header_bytes() -> [u8; JOURNAL_HEADER_LEN] {
    let mut header = [0u8; JOURNAL_HEADER_LEN];
    header[..JOURNAL_MAGIC.len()].copy_from_slice(JOURNAL_MAGIC);
    header[JOURNAL_MAGIC.len()..].copy_from_slice(&JOURNAL_FORMAT_VERSION.to_le_bytes());
    header
}

fn truncate_journal_file(path: &Path, len: u64) -> Result<(), ShaderCacheError> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|err| io_error(path, err))?;
    file.set_len(len).map_err(|err| io_error(path, err))
}

fn remove_journal_if_exists(path: &Path) -> Result<(), ShaderCacheError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_error(path, err)),
    }
}

fn io_error(path: &Path, err: io::Error) -> ShaderCacheError {
    ShaderCacheError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.bytes.len() {
            return None;
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        let arr: [u8; 4] = bytes.try_into().ok()?;
        Some(u32::from_le_bytes(arr))
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.take(8)?;
        let arr: [u8; 8] = bytes.try_into().ok()?;
        Some(u64::from_le_bytes(arr))
    }

    fn array32(&mut self) -> Option<[u8; 32]> {
        let bytes = self.take(32)?;
        let arr: [u8; 32] = bytes.try_into().ok()?;
        Some(arr)
    }
}

fn parse_canonical_key(bytes: &[u8]) -> Option<ShaderCacheKey> {
    let mut r = Reader::new(bytes);
    if r.take(KEY_DOMAIN.len())? != KEY_DOMAIN {
        return None;
    }
    if r.take(HASH_TAG.len())? != HASH_TAG {
        return None;
    }
    let shader_hash = r.array32()?;
    if r.take(STAGE_TAG.len())? != STAGE_TAG {
        return None;
    }
    let stage = r.u8()?;
    if r.take(DRIVER_TAG.len())? != DRIVER_TAG {
        return None;
    }
    let driver_version = r.u64()?;
    if r.take(AGILITY_TAG.len())? != AGILITY_TAG {
        return None;
    }
    let agility_len = usize::try_from(r.u64()?).ok()?;
    if agility_len > MAX_KEY_BYTES {
        return None;
    }
    let agility_bytes = r.take(agility_len)?;
    let agility_version = String::from_utf8(agility_bytes.to_vec()).ok()?;
    if r.take(FLAGS_TAG.len())? != FLAGS_TAG {
        return None;
    }
    let atole_flags = r.array32()?;
    if r.remaining() != 0 {
        return None;
    }
    Some(ShaderCacheKey {
        shader_hash,
        stage,
        driver_version,
        agility_version,
        atole_flags,
    })
}

struct ParsedFile {
    entries: BTreeMap<[u8; 32], CacheEntry>,
    rejected: u64,
}

fn parse_cache_file(bytes: &[u8]) -> Option<ParsedFile> {
    if bytes.len() > MAX_CACHE_FILE_BYTES || bytes.len() < HEADER_LEN + TRAILER_LEN {
        return None;
    }
    let (body, trailer) = bytes.split_at(bytes.len() - TRAILER_LEN);
    if blake3::hash(body).as_bytes() != trailer {
        return None;
    }

    let mut r = Reader::new(body);
    if r.take(CACHE_MAGIC.len())? != CACHE_MAGIC {
        return None;
    }
    if r.u32()? != CACHE_FORMAT_VERSION {
        return None;
    }
    let count = r.u32()? as usize;
    let budget = r.remaining() / MIN_ENTRY_LEN;
    if count > budget {
        return None;
    }

    let mut entries = BTreeMap::new();
    let mut rejected = 0u64;
    for _ in 0..count {
        let key_digest = r.array32()?;
        let key_len = r.u32()? as usize;
        let key_bytes = r.take(key_len)?;
        let stage = r.u8()?;
        let payload_len = r.u32()? as usize;
        if payload_len > MAX_PAYLOAD_BYTES {
            return None;
        }
        let payload = r.take(payload_len)?;
        let payload_digest = r.array32()?;

        let valid_key = if key_len <= MAX_KEY_BYTES {
            parse_canonical_key(key_bytes)
        } else {
            None
        };
        let Some(key) = valid_key else {
            rejected += 1;
            continue;
        };
        if key.stage != stage
            || key.key_digest() != key_digest
            || blake3::hash(payload).as_bytes() != &payload_digest
        {
            rejected += 1;
            continue;
        }
        entries.insert(
            key_digest,
            CacheEntry {
                key,
                key_digest,
                payload: payload.to_vec(),
                payload_digest,
            },
        );
    }
    if r.remaining() != 0 {
        return None;
    }
    Some(ParsedFile { entries, rejected })
}

struct ParsedJournal {
    /// Number of complete, valid records applied.
    records: u64,
    /// Number of complete records discarded for failed integrity checks.
    rejected: u64,
    /// Byte offset just after the last valid record (or after the header).
    valid_len: usize,
    /// True when the header magic and version were recognized.
    header_valid: bool,
}

fn parse_journal(bytes: &[u8], entries: &mut BTreeMap<[u8; 32], CacheEntry>) -> ParsedJournal {
    if bytes.len() < JOURNAL_HEADER_LEN
        || &bytes[..JOURNAL_MAGIC.len()] != JOURNAL_MAGIC
        || u32::from_le_bytes(
            bytes[JOURNAL_MAGIC.len()..JOURNAL_HEADER_LEN]
                .try_into()
                .unwrap_or([0; 4]),
        ) != JOURNAL_FORMAT_VERSION
    {
        return ParsedJournal {
            records: 0,
            rejected: 0,
            valid_len: 0,
            header_valid: false,
        };
    }

    let mut pos = JOURNAL_HEADER_LEN;
    let mut valid_len = JOURNAL_HEADER_LEN;
    let mut records = 0u64;
    let mut rejected = 0u64;
    while pos < bytes.len() {
        let mut r = Reader::new(&bytes[pos..]);
        // A record cut short at the end of the journal (crash mid-append) is
        // ignored without discarding the valid prefix.
        let Some(key_digest) = r.array32() else {
            break;
        };
        let Some(key_len) = r.u32() else {
            break;
        };
        if key_len as usize > MAX_KEY_BYTES {
            rejected += 1;
            break;
        }
        let Some(key_bytes) = r.take(key_len as usize) else {
            break;
        };
        let Some(stage) = r.u8() else {
            break;
        };
        let Some(payload_len) = r.u32() else {
            break;
        };
        if payload_len as usize > MAX_PAYLOAD_BYTES {
            rejected += 1;
            break;
        }
        let Some(payload) = r.take(payload_len as usize) else {
            break;
        };
        let Some(payload_digest) = r.array32() else {
            break;
        };
        let consumed = r.pos;
        let Some(key) = parse_canonical_key(key_bytes) else {
            rejected += 1;
            break;
        };
        if key.stage != stage
            || key.key_digest() != key_digest
            || blake3::hash(payload).as_bytes() != &payload_digest
        {
            rejected += 1;
            break;
        }
        entries.insert(
            key_digest,
            CacheEntry {
                key,
                key_digest,
                payload: payload.to_vec(),
                payload_digest,
            },
        );
        records += 1;
        pos += consumed;
        valid_len = pos;
    }
    ParsedJournal {
        records,
        rejected,
        valid_len,
        header_valid: true,
    }
}

fn serialize_file(entries: &BTreeMap<[u8; 32], CacheEntry>) -> Result<Vec<u8>, ShaderCacheError> {
    let count = u32::try_from(entries.len()).map_err(|_| ShaderCacheError::CacheTooLarge {
        len: usize::MAX,
        max: MAX_CACHE_FILE_BYTES,
    })?;
    let mut out = Vec::new();
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    for entry in entries.values() {
        let key_bytes = entry.key.canonical_bytes();
        let key_len = u32::try_from(key_bytes.len()).map_err(|_| {
            ShaderCacheError::CacheTooLarge {
                len: out.len(),
                max: MAX_CACHE_FILE_BYTES,
            }
        })?;
        let payload_len = u32::try_from(entry.payload.len()).map_err(|_| {
            ShaderCacheError::CacheTooLarge {
                len: out.len(),
                max: MAX_CACHE_FILE_BYTES,
            }
        })?;
        out.extend_from_slice(&entry.key_digest);
        out.extend_from_slice(&key_len.to_le_bytes());
        out.extend_from_slice(&key_bytes);
        out.push(entry.key.stage);
        out.extend_from_slice(&payload_len.to_le_bytes());
        out.extend_from_slice(&entry.payload);
        out.extend_from_slice(&entry.payload_digest);
        if out.len() + TRAILER_LEN > MAX_CACHE_FILE_BYTES {
            return Err(ShaderCacheError::CacheTooLarge {
                len: out.len() + TRAILER_LEN,
                max: MAX_CACHE_FILE_BYTES,
            });
        }
    }
    let digest = blake3::hash(&out);
    out.extend_from_slice(digest.as_bytes());
    Ok(out)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ShaderCacheError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| -> Result<(), ShaderCacheError> {
        {
            let mut file = std::fs::File::create(&tmp).map_err(|err| io_error(&tmp, err))?;
            file.write_all(bytes).map_err(|err| io_error(&tmp, err))?;
            file.sync_all().map_err(|err| io_error(&tmp, err))?;
        }
        std::fs::rename(&tmp, path).map_err(|err| io_error(path, err))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "atole-core-shader-cache-{}-{}-{name}",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn cache_path(&self) -> PathBuf {
            self.0.join(CACHE_FILE_NAME)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn flags(parts: &[&str]) -> [u8; 32] {
        compute_flags_digest(parts)
    }

    fn sample_key(stage: u8, shader_seed: u8) -> ShaderCacheKey {
        ShaderCacheKey::new(
            [shader_seed; 32],
            stage,
            0x1234_5678_9abc_def0,
            current_agility_version(),
            flags(&["amd-guardrails=1", "dxr-fallback=1", "skip-shadow-far=1"]),
        )
    }

    fn tmp_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".tmp-"))
            })
            .collect()
    }

    fn encoded_record_len(key: &ShaderCacheKey, payload_len: usize) -> usize {
        32 + 4 + key.canonical_bytes().len() + 1 + 4 + payload_len + 32
    }

    fn journal_mode_limits() -> CacheLimits {
        CacheLimits {
            journal_threshold_bytes: 1,
            ..CacheLimits::default()
        }
    }

    fn truncate_file(path: &Path, len: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(len).unwrap();
    }

    #[test]
    fn roundtrip_two_stages() {
        let temp = TempDir::new("roundtrip");
        let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
        assert!(cache.is_empty());
        assert_eq!(cache.path(), temp.cache_path());

        let vs_key = sample_key(0, 1);
        let ps_key = sample_key(1, 2);
        let vs = b"vertex-dxil-payload".to_vec();
        let ps = b"pixel-dxil-payload".to_vec();
        cache.put(vs_key.clone(), &vs).unwrap();
        cache.put(ps_key.clone(), &ps).unwrap();
        assert_eq!(cache.len(), 2);

        assert_eq!(cache.get(&vs_key), Some(vs));
        assert_eq!(cache.get(&ps_key), Some(ps));
        assert_eq!(cache.hits(), 2);
        assert_eq!(cache.misses(), 0);
        assert_eq!(cache.corrupt_entries(), 0);
        assert!(!cache.file_corrupt());
    }

    #[test]
    fn changing_any_key_component_misses() {
        let temp = TempDir::new("invalidate");
        let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
        let key = sample_key(0, 7);
        let payload = b"compiled-pipeline".to_vec();
        cache.put(key.clone(), &payload).unwrap();
        assert_eq!(cache.get(&key), Some(payload));

        let mut changed = key.clone();
        changed.shader_hash[0] ^= 0x01;
        assert_eq!(cache.get(&changed), None);

        let mut changed = key.clone();
        changed.stage = 1;
        assert_eq!(cache.get(&changed), None);

        let mut changed = key.clone();
        changed.driver_version ^= 1;
        assert_eq!(cache.get(&changed), None);

        let mut changed = key.clone();
        changed.agility_version = "1.620.2/621".to_string();
        assert_eq!(cache.get(&changed), None);

        let mut changed = key.clone();
        changed.atole_flags[31] ^= 0x80;
        assert_eq!(cache.get(&changed), None);

        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 5);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn warm_restart_reuses_compatible_entries() {
        let temp = TempDir::new("warm");
        let key = sample_key(2, 9);
        let payload = b"compute-pipeline".to_vec();
        {
            let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
            cache.put(key.clone(), &payload).unwrap();
        }
        {
            let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
            assert!(!cache.file_corrupt());
            assert_eq!(cache.len(), 1);
            assert_eq!(cache.get(&key), Some(payload));
            assert_eq!(cache.hits(), 1);
            assert_eq!(cache.misses(), 0);
        }
        // A different flag set in the new process misses without corruption.
        let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
        let mut other_flags = key.clone();
        other_flags.atole_flags = flags(&["amd-guardrails=0", "dxr-fallback=1"]);
        assert_eq!(cache.get(&other_flags), None);
        assert_eq!(cache.corrupt_entries(), 0);
    }

    #[test]
    fn corrupt_file_is_ignored_and_rewritten() {
        let temp = TempDir::new("corrupt-garbage");
        let path = temp.cache_path();
        std::fs::write(&path, b"not a cache file at all").unwrap();

        let mut cache = ShaderCache::open(&path).unwrap();
        assert!(cache.is_empty());
        assert!(cache.file_corrupt());
        assert!(cache.corrupt_entries() >= 1);

        let key = sample_key(0, 3);
        let payload = b"fresh-entry".to_vec();
        cache.put(key.clone(), &payload).unwrap();

        let reopened = ShaderCache::open(&path).unwrap();
        assert!(!reopened.file_corrupt());
        let mut reopened = reopened;
        assert_eq!(reopened.get(&key), Some(payload));
    }

    #[test]
    fn altered_payload_is_rejected_without_panic() {
        let temp = TempDir::new("corrupt-payload");
        let path = temp.cache_path();
        let key = sample_key(1, 4);
        {
            let mut cache = ShaderCache::open(&path).unwrap();
            cache.put(key.clone(), b"original-payload").unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let needle = b"original-payload";
        let pos = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        bytes[pos] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();

        let mut cache = ShaderCache::open(&path).unwrap();
        assert_eq!(cache.get(&key), None);
        assert!(cache.file_corrupt() || cache.corrupt_entries() > 0);

        cache.put(key.clone(), b"repaired-payload").unwrap();
        let mut reopened = ShaderCache::open(&path).unwrap();
        assert!(!reopened.file_corrupt());
        assert_eq!(reopened.get(&key), Some(b"repaired-payload".to_vec()));
    }

    #[test]
    fn unknown_format_version_is_treated_as_corrupt() {
        let temp = TempDir::new("version");
        let path = temp.cache_path();
        {
            let mut cache = ShaderCache::open(&path).unwrap();
            cache.put(sample_key(0, 5), b"payload").unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let version_at = CACHE_MAGIC.len();
        bytes[version_at..version_at + 4].copy_from_slice(&2u32.to_le_bytes());
        let body_len = bytes.len() - TRAILER_LEN;
        let digest = *blake3::hash(&bytes[..body_len]).as_bytes();
        bytes[body_len..].copy_from_slice(&digest);
        std::fs::write(&path, &bytes).unwrap();

        let cache = ShaderCache::open(&path).unwrap();
        assert!(cache.is_empty());
        assert!(cache.file_corrupt());
    }

    #[test]
    fn invalid_entry_inside_valid_file_is_discarded() {
        let temp = TempDir::new("entry-digest");
        let path = temp.cache_path();
        let key = sample_key(0, 6);
        {
            let mut cache = ShaderCache::open(&path).unwrap();
            cache.put(key.clone(), b"payload").unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        // Flip a payload byte, then repair the file trailer so the file is
        // structurally valid while the entry digest is wrong.
        let needle = b"payload";
        let pos = bytes.windows(needle.len()).position(|w| w == needle).unwrap();
        bytes[pos] ^= 0x01;
        let body_len = bytes.len() - TRAILER_LEN;
        let digest = *blake3::hash(&bytes[..body_len]).as_bytes();
        bytes[body_len..].copy_from_slice(&digest);
        std::fs::write(&path, &bytes).unwrap();

        let mut cache = ShaderCache::open(&path).unwrap();
        assert!(!cache.file_corrupt());
        assert_eq!(cache.corrupt_entries(), 1);
        assert!(cache.is_empty());
        assert_eq!(cache.get(&key), None);
    }

    #[test]
    fn writes_are_atomic_and_leave_no_temp_files() {
        let temp = TempDir::new("atomic");
        let path = temp.cache_path();
        let mut cache = ShaderCache::open(&path).unwrap();
        cache.put(sample_key(0, 1), b"one").unwrap();
        cache.put(sample_key(1, 2), b"two").unwrap();
        assert!(tmp_files(temp.path()).is_empty());

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(CACHE_MAGIC));
        let version = u32::from_le_bytes(bytes[10..14].try_into().unwrap());
        assert_eq!(version, CACHE_FORMAT_VERSION);
        let body_len = bytes.len() - TRAILER_LEN;
        assert_eq!(
            blake3::hash(&bytes[..body_len]).as_bytes(),
            &bytes[body_len..]
        );

        cache.invalidate_all().unwrap();
        assert!(cache.is_empty());
        assert!(tmp_files(temp.path()).is_empty());
        let reopened = ShaderCache::open(&path).unwrap();
        assert!(reopened.is_empty());
        assert!(!reopened.file_corrupt());
    }

    #[test]
    fn failed_persist_rolls_back_and_cleans_temp() {
        let temp = TempDir::new("rollback");
        let blocker = temp.path().join("blocked-parent");
        std::fs::write(&blocker, b"file, not a directory").unwrap();
        let path = blocker.join(CACHE_FILE_NAME);
        let mut cache = ShaderCache::open(&path).unwrap();
        let key = sample_key(0, 8);
        let err = cache.put(key.clone(), b"payload").unwrap_err();
        assert!(matches!(err, ShaderCacheError::Io { .. }));
        assert!(cache.is_empty());
        assert_eq!(cache.get(&key), None);
        assert!(!path.exists());
        assert!(tmp_files(temp.path()).is_empty());
    }

    #[test]
    fn flags_digest_is_deterministic_ordered_and_boundary_sensitive() {
        let base = flags(&["amd-guardrails=1", "dxr-fallback=1", "skip-shadow-far=1"]);
        assert_eq!(
            base,
            flags(&["amd-guardrails=1", "dxr-fallback=1", "skip-shadow-far=1"])
        );
        assert_ne!(
            base,
            flags(&["dxr-fallback=1", "amd-guardrails=1", "skip-shadow-far=1"])
        );
        assert_ne!(
            flags(&["amd-guardrails=1", "dxr-fallback=0", "skip-shadow-far=1"]),
            base
        );
        assert_ne!(flags(&["ab"]), flags(&["a", "b"]));
        assert_ne!(flags(&[""]), flags(&["a"]));
        assert_ne!(flags(&["a", ""]), flags(&["a"]));
        assert_eq!(flags(&[]), flags(&[]));
    }

    #[test]
    fn key_canonical_bytes_and_digest_are_stable() {
        let key = sample_key(3, 11);
        assert_eq!(key.canonical_bytes(), key.canonical_bytes());
        assert_eq!(key.key_digest(), key.key_digest());

        let mut changed = key.clone();
        changed.shader_hash[0] ^= 1;
        assert_ne!(key.key_digest(), changed.key_digest());

        let mut changed = key.clone();
        changed.stage = 4;
        assert_ne!(key.key_digest(), changed.key_digest());

        let mut changed = key.clone();
        changed.driver_version = key.driver_version.wrapping_add(1);
        assert_ne!(key.key_digest(), changed.key_digest());

        let mut changed = key.clone();
        changed.agility_version.push('x');
        assert_ne!(key.key_digest(), changed.key_digest());

        let mut changed = key.clone();
        changed.atole_flags[0] ^= 1;
        assert_ne!(key.key_digest(), changed.key_digest());
    }

    #[test]
    fn payload_size_limit_is_enforced() {
        let temp = TempDir::new("limit");
        let mut cache = ShaderCache::open(temp.cache_path()).unwrap();
        let oversized = vec![0u8; MAX_PAYLOAD_BYTES + 1];
        let err = cache.put(sample_key(0, 12), &oversized).unwrap_err();
        assert!(matches!(
            err,
            ShaderCacheError::PayloadTooLarge {
                len,
                max
            } if len == MAX_PAYLOAD_BYTES + 1 && max == MAX_PAYLOAD_BYTES
        ));
        assert!(cache.is_empty());
        assert!(!temp.cache_path().exists());
    }

    #[test]
    fn cache_inside_repo_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("atole-shaders-inside-repo.bin");
        let err = ShaderCache::open(&inside).unwrap_err();
        assert!(matches!(err, ShaderCacheError::Policy(_)));
        assert!(!inside.exists());
    }

    #[test]
    fn current_agility_version_matches_pinned_sdk() {
        assert_eq!(current_agility_version(), "1.620.2/620");
    }

    #[test]
    fn truncated_files_open_empty() {
        let temp = TempDir::new("truncated");
        let path = temp.cache_path();
        for bytes in [
            b"".as_slice(),
            b"ATSH".as_slice(),
            b"ATSHCACHE\0".as_slice(),
            &[0u8; HEADER_LEN + TRAILER_LEN],
        ] {
            std::fs::write(&path, bytes).unwrap();
            let cache = ShaderCache::open(&path).unwrap();
            assert!(cache.is_empty());
            assert!(cache.file_corrupt(), "len={}", bytes.len());
        }
    }

    #[test]
    fn journal_transition_on_threshold_and_append_keeps_main_unchanged() {
        let temp = TempDir::new("journal-transition");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let mut cache = ShaderCache::open(&path).unwrap();
        let key1 = sample_key(0, 21);
        let key2 = sample_key(1, 22);
        let key3 = sample_key(2, 23);

        cache.put(key1.clone(), b"first-entry").unwrap();
        assert!(path.exists());
        assert!(!journal.exists());
        assert!(!cache.journal_mode);

        // Put the threshold at the current serialized size so the next put
        // crosses it and persists the main file once before switching.
        let threshold = estimated_file_bytes(&cache.entries);
        cache.journal_threshold_bytes = threshold;
        cache.put(key2.clone(), b"second-entry").unwrap();
        assert!(cache.journal_mode);
        assert!(!journal.exists());
        let main_after_crossing = std::fs::read(&path).unwrap();
        let parsed = parse_cache_file(&main_after_crossing).unwrap();
        assert_eq!(parsed.entries.len(), 2);

        cache.put(key3.clone(), b"third-entry").unwrap();
        assert!(journal.exists());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            main_after_crossing,
            "journal append must not rewrite the main file"
        );
        let journal_bytes = std::fs::read(&journal).unwrap();
        assert!(journal_bytes.starts_with(JOURNAL_MAGIC));
        assert_eq!(
            &journal_bytes[JOURNAL_MAGIC.len()..JOURNAL_HEADER_LEN],
            &JOURNAL_FORMAT_VERSION.to_le_bytes()
        );
        assert_eq!(
            journal_bytes.len(),
            JOURNAL_HEADER_LEN + encoded_record_len(&key3, b"third-entry".len())
        );
        assert!(tmp_files(temp.path()).is_empty());
    }

    #[test]
    fn reopen_replays_main_and_journal() {
        let temp = TempDir::new("journal-replay");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let main_key = sample_key(0, 31);
        let journal_key = sample_key(0, 32);
        {
            let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
            // First put creates the main file, then crosses the threshold.
            cache.put(main_key.clone(), b"main-entry").unwrap();
            assert!(cache.journal_mode);
            assert!(!journal.exists());
            cache.put(journal_key.clone(), b"journal-entry").unwrap();
            assert!(journal.exists());
        }
        let main_entries = parse_cache_file(&std::fs::read(&path).unwrap())
            .unwrap()
            .entries;
        assert_eq!(main_entries.len(), 1);
        assert!(main_entries.contains_key(&main_key.key_digest()));

        let mut reopened = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(!reopened.file_corrupt());
        assert_eq!(reopened.corrupt_entries(), 0);
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.get(&main_key), Some(b"main-entry".to_vec()));
        assert_eq!(
            reopened.get(&journal_key),
            Some(b"journal-entry".to_vec())
        );
    }

    #[test]
    fn journal_replaces_existing_entry_and_reopen_uses_latest() {
        let temp = TempDir::new("journal-replace");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let main_key = sample_key(0, 41);
        let old_key = sample_key(0, 42);
        let new_key = sample_key(0, 43);
        {
            let mut cache = ShaderCache::open(&path).unwrap();
            cache.put(main_key.clone(), b"main-payload").unwrap();
            cache.put(old_key.clone(), b"old-payload").unwrap();
        }
        let main_before = std::fs::read(&path).unwrap();
        let limits = journal_mode_limits();
        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(cache.journal_mode);
        cache.put(new_key.clone(), b"journal-new").unwrap();
        cache.put(old_key.clone(), b"new-payload").unwrap();
        assert!(journal.exists());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            main_before,
            "existing large main file must not be rewritten"
        );
        assert_eq!(cache.len(), 3);

        let mut reopened = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(!reopened.file_corrupt());
        assert_eq!(reopened.len(), 3);
        assert_eq!(reopened.get(&main_key), Some(b"main-payload".to_vec()));
        assert_eq!(reopened.get(&new_key), Some(b"journal-new".to_vec()));
        assert_eq!(reopened.get(&old_key), Some(b"new-payload".to_vec()));
    }

    #[test]
    fn truncated_journal_tail_is_ignored_and_repaired() {
        let temp = TempDir::new("journal-truncated-tail");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let main_key = sample_key(0, 51);
        let key2 = sample_key(0, 52);
        let key3 = sample_key(0, 53);
        let key4 = sample_key(0, 54);
        {
            let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
            cache.put(main_key.clone(), b"main").unwrap();
            cache.put(key2.clone(), b"second").unwrap();
            cache.put(key3.clone(), b"third").unwrap();
        }
        let full_len = std::fs::metadata(&journal).unwrap().len();
        truncate_file(&journal, full_len - 5);

        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(!cache.file_corrupt());
        assert_eq!(cache.corrupt_entries(), 0);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&main_key), Some(b"main".to_vec()));
        assert_eq!(cache.get(&key2), Some(b"second".to_vec()));
        assert_eq!(cache.get(&key3), None);
        assert_eq!(
            std::fs::metadata(&journal).unwrap().len(),
            (JOURNAL_HEADER_LEN + encoded_record_len(&key2, b"second".len())) as u64
        );
        assert!(tmp_files(temp.path()).is_empty());

        // Subsequent appends continue after the repaired valid prefix.
        cache.put(key4.clone(), b"fourth").unwrap();
        let mut reopened = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert_eq!(reopened.len(), 3);
        assert_eq!(reopened.get(&key2), Some(b"second".to_vec()));
        assert_eq!(reopened.get(&key4), Some(b"fourth".to_vec()));
        assert_eq!(reopened.corrupt_entries(), 0);
    }

    #[test]
    fn corrupt_journal_record_is_counted_and_stops_replay() {
        let temp = TempDir::new("journal-corrupt-record");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let main_key = sample_key(0, 61);
        let key2 = sample_key(0, 62);
        let key3 = sample_key(0, 63);
        {
            let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
            cache.put(main_key.clone(), b"main").unwrap();
            cache.put(key2.clone(), b"journal-good-one").unwrap();
            cache.put(key3.clone(), b"journal-after-corrupt").unwrap();
        }
        let mut bytes = std::fs::read(&journal).unwrap();
        let needle = b"journal-good-one";
        let pos = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        bytes[pos] ^= 0x01;
        std::fs::write(&journal, &bytes).unwrap();

        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(!cache.file_corrupt());
        assert_eq!(cache.corrupt_entries(), 1);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&main_key), Some(b"main".to_vec()));
        assert_eq!(cache.get(&key2), None);
        assert_eq!(cache.get(&key3), None);
        assert_eq!(
            std::fs::metadata(&journal).unwrap().len(),
            JOURNAL_HEADER_LEN as u64
        );
    }

    #[test]
    fn open_compacts_journal_when_threshold_exceeded() {
        for (index, (compact_bytes, compact_records)) in
            [(1usize, usize::MAX), (usize::MAX, 1usize)]
                .into_iter()
                .enumerate()
        {
            let temp = TempDir::new(&format!("journal-compact-{index}"));
            let path = temp.cache_path();
            let journal = journal_path_for(&path);
            let limits = CacheLimits {
                journal_threshold_bytes: 1,
                compact_journal_bytes: compact_bytes,
                compact_journal_records: compact_records,
                max_cache_bytes: MAX_CACHE_FILE_BYTES,
            };
            let main_key = sample_key(0, 70 + index as u8);
            let journal_key = sample_key(0, 72 + index as u8);
            {
                let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
                cache.put(main_key.clone(), b"main-entry").unwrap();
                cache.put(journal_key.clone(), b"journal-entry").unwrap();
                assert!(journal.exists());
            }

            let mut reopened = ShaderCache::open_with_limits(&path, limits).unwrap();
            assert!(!journal.exists(), "case {index}: journal must be removed");
            assert!(!reopened.file_corrupt());
            assert_eq!(reopened.corrupt_entries(), 0);
            assert_eq!(reopened.len(), 2);
            assert_eq!(reopened.get(&main_key), Some(b"main-entry".to_vec()));
            assert_eq!(
                reopened.get(&journal_key),
                Some(b"journal-entry".to_vec())
            );
            assert!(tmp_files(temp.path()).is_empty());
            let main_entries = parse_cache_file(&std::fs::read(&path).unwrap())
                .unwrap()
                .entries;
            assert_eq!(main_entries.len(), 2);
        }
    }

    #[test]
    fn journal_append_failure_rolls_back_map() {
        let temp = TempDir::new("journal-append-failure");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let key1 = sample_key(0, 81);
        let key2 = sample_key(0, 82);
        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        cache.put(key1.clone(), b"original").unwrap();
        assert!(cache.journal_mode);
        assert!(!journal.exists());

        std::fs::create_dir(&journal).unwrap();
        let err = cache.put(key2.clone(), b"second").unwrap_err();
        assert!(matches!(err, ShaderCacheError::Io { .. }));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&key1), Some(b"original".to_vec()));
        assert_eq!(cache.get(&key2), None);

        let err = cache.put(key1.clone(), b"replacement").unwrap_err();
        assert!(matches!(err, ShaderCacheError::Io { .. }));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&key1), Some(b"original".to_vec()));
        assert!(tmp_files(temp.path()).is_empty());
    }

    #[test]
    fn invalidate_all_removes_journal_and_writes_empty_main() {
        let temp = TempDir::new("journal-invalidate");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let key1 = sample_key(0, 91);
        let key2 = sample_key(0, 92);
        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        cache.put(key1.clone(), b"main").unwrap();
        cache.put(key2.clone(), b"journal").unwrap();
        assert!(journal.exists());

        cache.invalidate_all().unwrap();
        assert!(cache.is_empty());
        assert!(!journal.exists());
        assert!(path.exists());
        assert!(tmp_files(temp.path()).is_empty());
        let reopened = ShaderCache::open(&path).unwrap();
        assert!(reopened.is_empty());
        assert!(!reopened.file_corrupt());
        assert_eq!(reopened.corrupt_entries(), 0);

        let fresh = sample_key(0, 93);
        cache.put(fresh.clone(), b"fresh").unwrap();
        assert!(!journal.exists());
        let mut reopened = ShaderCache::open(&path).unwrap();
        assert_eq!(reopened.get(&fresh), Some(b"fresh".to_vec()));
    }

    #[test]
    fn journal_logical_size_limit_is_enforced() {
        let temp = TempDir::new("journal-size-limit");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let max_cache_bytes = 700usize;
        let limits = CacheLimits {
            journal_threshold_bytes: 1,
            max_cache_bytes,
            ..CacheLimits::default()
        };
        let key1 = sample_key(0, 101);
        let key2 = sample_key(0, 102);
        let key3 = sample_key(0, 103);
        let payload = b"1234567890";
        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        cache.put(key1.clone(), payload).unwrap();
        cache.put(key2.clone(), payload).unwrap();
        assert!(journal.exists());
        let journal_before = std::fs::read(&journal).unwrap();

        let expected_total = estimated_file_bytes(&cache.entries)
            .saturating_add(encoded_record_len(&key3, payload.len()));
        assert!(expected_total > max_cache_bytes);
        let err = cache.put(key3.clone(), payload).unwrap_err();
        assert!(matches!(
            err,
            ShaderCacheError::CacheTooLarge { len, max }
                if len == expected_total && max == max_cache_bytes
        ));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&key1), Some(payload.to_vec()));
        assert_eq!(cache.get(&key2), Some(payload.to_vec()));
        assert_eq!(cache.get(&key3), None);
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);

        let large = vec![b'x'; 500];
        let err = cache.put(key1.clone(), &large).unwrap_err();
        assert!(matches!(
            err,
            ShaderCacheError::CacheTooLarge { max, .. } if max == max_cache_bytes
        ));
        assert_eq!(cache.get(&key1), Some(payload.to_vec()));
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
        assert!(tmp_files(temp.path()).is_empty());
    }

    #[test]
    fn corrupt_main_forces_full_rewrite_before_journal() {
        let temp = TempDir::new("journal-corrupt-main");
        let path = temp.cache_path();
        let journal = journal_path_for(&path);
        let limits = journal_mode_limits();
        let key1 = sample_key(0, 111);
        let key2 = sample_key(0, 112);
        let key3 = sample_key(0, 113);
        {
            let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
            cache.put(key1.clone(), b"main").unwrap();
            cache.put(key2.clone(), b"journal").unwrap();
            assert!(journal.exists());
        }
        std::fs::write(&path, b"corrupt main file").unwrap();

        let mut cache = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(cache.file_corrupt());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&key2), Some(b"journal".to_vec()));
        assert!(!cache.journal_mode);
        assert!(journal.exists());

        cache.put(key3.clone(), b"after-cure").unwrap();
        assert!(cache.journal_mode);
        assert!(!journal.exists());
        assert!(std::fs::read(&path).unwrap().starts_with(CACHE_MAGIC));
        let mut reopened = ShaderCache::open_with_limits(&path, limits).unwrap();
        assert!(!reopened.file_corrupt());
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.get(&key2), Some(b"journal".to_vec()));
        assert_eq!(reopened.get(&key3), Some(b"after-cure".to_vec()));
        assert!(tmp_files(temp.path()).is_empty());
    }
}

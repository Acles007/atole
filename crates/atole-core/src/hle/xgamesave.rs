//! XGameSave: the user's game saves, kept on the host under the storage root
//! (`storage::saves_root()`). Ported from `refs/vodka`
//! `larp-hle/src/modules/xgamesave.rs`.
//!
//! An update is all or nothing: each one writes a complete new version of the
//! container (`v<N>.new/`, unchanged blobs hard-linked from the previous
//! version), flushed to disk, and one directory rename commits it (`v<N>`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_void, CString};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use super::xasync::{self, AsyncBlock, E_INVALIDARG};
use super::xgameruntime::{
    add_ref, missing, put, text, Guid, Interface, Methods, Object, HRESULT, S_OK,
};
use super::{storage, xuser};
use crate::logging;

mod layout;
mod order;
use layout::{
    container_dir, file_name, legacy_name, linked, manifest, version_number, BLOB_COUNT, MANIFEST,
    QUOTA,
};

pub const PROVIDER: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As the title (2026) asks for it; every slot it calls takes the public
/// API's arguments in the same order as under the provider's own id.
pub const IID_2026: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

pub static OBJECT: Object = Object::new("game save", &VTABLE);
pub const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

// The public API's error codes.
pub const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
pub const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
pub const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
pub const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
pub const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
pub const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
pub const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;
const TRACE_LIMIT: u64 = 8;
static SAVES: LazyLock<Arc<order::Order>> = LazyLock::new(Arc::default);

fn saves_lock() -> order::Turn<'static> {
    SAVES.enter()
}

fn log_bounded(counter: &AtomicU64, detail: impl FnOnce(u64) -> String) {
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= TRACE_LIMIT {
        logging::info(format_args!("{}", detail(n)));
    }
}

macro_rules! save_warning {
    ($operation:literal, $category:expr) => {{
        use std::sync::atomic::AtomicBool;
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=xgamesave_warn op={} category={}",
                $operation,
                $category,
            ));
        }
    }};
    ($operation:literal, $category:expr, $hr:expr) => {{
        use std::sync::atomic::AtomicBool;
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=xgamesave_warn op={} category={} hresult=0x{:08X}",
                $operation,
                $category,
                ($hr) as u32,
            ));
        }
    }};
}

/// Documented: the path part (up to the last `/`) letters, digits, `_` and
/// `/`; the file part letters, digits, `_`, `.` and `-`, not empty, not
/// ending in `.`, no `..`; 256 characters at most.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    highest: u64,
    name: String,
    display: String,
    blobs: Vec<String>,
    blob_sizes: Vec<u64>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn summary(self) -> Summary {
        Summary {
            dir: self.dir,
            name: self.name,
            display: self.display,
            count: self.blobs.len() as u32,
            bytes: self.blob_sizes.iter().sum(),
        }
    }

    fn replaced_bytes(&self, changes: &[(String, Option<Vec<u8>>)]) -> u64 {
        self.blobs
            .iter()
            .zip(&self.blob_sizes)
            .filter(|(n, _)| changes.iter().any(|(c, _)| c == *n))
            .map(|(_, size)| size)
            .sum()
    }
}

struct Summary {
    dir: PathBuf,
    name: String,
    display: String,
    count: u32,
    bytes: u64,
}

fn current(dir: &Path) -> std::io::Result<Option<Version>> {
    let mut committed = Vec::new();
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(n) = version_number(&file) {
            highest = highest.max(n);
            if entry.file_type()?.is_dir() {
                committed.push(n);
            }
        } else if file.strip_suffix(".new").and_then(version_number).is_some() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    committed.sort_unstable_by(|a, b| b.cmp(a));
    for (i, number) in committed.iter().enumerate() {
        let path = dir.join(format!("v{number}"));
        let Some(layout::Manifest {
            name,
            display,
            blobs,
            blob_sizes,
        }) = layout::complete_manifest(&path)?
        else {
            continue;
        };
        for old in &committed[i + 1..] {
            let _ = std::fs::remove_dir_all(dir.join(format!("v{old}")));
        }
        return Ok(Some(Version {
            dir: path,
            highest,
            name,
            display,
            blobs,
            blob_sizes,
        }));
    }
    if highest == 0 {
        Ok(None)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no complete committed save version",
        ))
    }
}

fn current_named(dir: &Path, name: &str) -> std::io::Result<Option<Version>> {
    match current(dir) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
}

fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let staged = dir.join(format!("v{number}.new"));
    if staged.exists() {
        std::fs::remove_dir_all(&staged)?;
    }
    std::fs::create_dir_all(&staged)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    for (i, (_, source)) in blobs.iter().enumerate() {
        let path = staged.join(i.to_string());
        match source {
            Source::Data(data) => write(path, data)?,
            Source::Kept(from) => {
                std::fs::hard_link(from, &path).or_else(|_| copy_flushed(from, &path))?
            }
        }
    }
    let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
    write(staged.join(BLOB_COUNT), &(names.len() as u32).to_le_bytes())?;
    write(staged.join(MANIFEST), &manifest(name, display, &names))?;
    std::fs::rename(&staged, dir.join(format!("v{number}")))?;
    Ok(())
}

fn copy_flushed(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::File::create_new(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()
}

fn versioned_folder(file: &str) -> bool {
    file.rsplit_once('~').is_some_and(|(_, suffix)| {
        suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn summaries(root: &Path) -> Vec<Summary> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            save_warning!("scan_provider", e.kind());
            return out;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                save_warning!("scan_provider_entry", e.kind());
                continue;
            }
        };
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && !linked(&m)) {
            continue;
        }
        if file.strip_suffix(".gone").is_some_and(versioned_folder) {
            let _ = std::fs::remove_dir_all(&path);
        } else if versioned_folder(&file) {
            match current(&path) {
                Ok(Some(v)) => out.push(v.summary()),
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => save_warning!("discover_container", e.kind()),
            }
        } else if let Some(name) = legacy_name(&file) {
            match migrate(root, &name, &path) {
                Ok(Some(dir)) => match current_named(&dir, &name) {
                    Ok(Some(v)) => out.push(v.summary()),
                    Ok(None) => {}
                    Err(e) => save_warning!("recheck_container", e.kind()),
                },
                Ok(None) => {}
                Err(e) => save_warning!("migrate_legacy", e.kind()),
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.dir.parent().cmp(&b.dir.parent())));
    out.dedup_by(|a, b| a.name == b.name && a.dir.parent() == b.dir.parent());
    out
}

fn migrate(root: &Path, name: &str, old: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::fs;
    use std::io::{Error, ErrorKind};

    let dir = container_dir(root, name);
    if dir.try_exists()? && (linked(&fs::symlink_metadata(&dir)?) || current(&dir)?.is_some()) {
        return Ok(None);
    }
    let legacy = layout::legacy_contents(old)?;
    if legacy.blobs.is_empty() {
        return Ok(None);
    }
    let display = legacy.display;
    let display_path = old.join(".display");
    let mut blobs = Vec::with_capacity(legacy.blobs.len());
    for (blob, path, size) in legacy.blobs {
        let data = fs::read(&path)?;
        if data.len() as u64 != size {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "legacy blob changed while reading",
            ));
        }
        blobs.push((blob, path, data));
    }
    let sources: Vec<_> = blobs
        .iter()
        .map(|(n, _, data)| (n.as_str(), Source::Data(data)))
        .collect();
    commit(&dir, 1, name, display.as_deref().unwrap_or(""), &sources)?;

    for (_, path, data) in blobs {
        if fs::read(&path).is_ok_and(|bytes| bytes == data) {
            let _ = fs::remove_file(path);
        }
    }
    if let Some(display) = display {
        if fs::read_to_string(&display_path).is_ok_and(|s| s == display) {
            let _ = fs::remove_file(display_path);
        }
    }
    let _ = fs::remove_dir(old);
    Ok(Some(dir))
}

fn used_bytes(root: &Path) -> u64 {
    summaries(root).iter().map(|v| v.bytes).sum()
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
#[derive(Clone)]
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    changes: Vec<(String, Option<Vec<u8>>)>,
}

fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: as in `get`; closing ends the handle.
        drop(unsafe { Box::from_raw(handle) });
    }
}

impl Provider {
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves
            .join(format!("{:016X}", xuser::XUID))
            .join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|e| {
            save_warning!("create_provider", e.kind(), NO_ACCESS);
            NO_ACCESS
        })?;
        let _saves = saves_lock();
        summaries(&root);
        Ok(Provider { root })
    }

    fn remaining(&self) -> u64 {
        let _saves = saves_lock();
        remaining(&self.root)
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

fn disk_free(root: &Path) -> u64 {
    let free = storage::disk_free(root);
    if free == u64::MAX {
        save_warning!("query_disk_space", "unknown");
    }
    free
}

fn remaining(root: &Path) -> u64 {
    QUOTA
        .saturating_sub(used_bytes(root))
        .min(disk_free(root))
}

fn no_room(written: u64, replaced: u64, used: u64, free: u64) -> Option<HRESULT> {
    if written > QUOTA.saturating_sub(used) + replaced {
        save_warning!("submit_update", "quota_exceeded", QUOTA_EXCEEDED);
        Some(QUOTA_EXCEEDED)
    } else if written > free {
        save_warning!(
            "submit_update",
            "insufficient_disk_space",
            OUT_OF_LOCAL_STORAGE
        );
        Some(OUT_OF_LOCAL_STORAGE)
    } else {
        None
    }
}

macro_rules! io_error {
    ($operation:literal, $e:ident) => {{
        let hr = if $e.kind() == std::io::ErrorKind::StorageFull {
            OUT_OF_LOCAL_STORAGE
        } else {
            NO_ACCESS
        };
        save_warning!($operation, $e.kind(), hr);
        hr
    }};
}

impl Update {
    #[cfg(test)]
    fn submit(&self) -> HRESULT {
        self.apply(saves_lock())
    }

    fn apply(&self, _turn: order::Turn<'_>) -> HRESULT {
        let mut current = match current(&self.dir) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return io_error!("load_update_base", e),
        };
        if current.is_none() {
            if let Some(root) = self.dir.parent() {
                let legacy = match legacy_dir(root, &self.name) {
                    Ok(path) => path,
                    Err(e) => return io_error!("find_legacy", e),
                };
                if let Some(old) = legacy {
                    match migrate(root, &self.name, &old) {
                        Ok(Some(dir)) => match current_named(&dir, &self.name) {
                            Ok(Some(v)) => current = Some(v),
                            _ => return NO_ACCESS,
                        },
                        Ok(None) => {}
                        Err(e) => return io_error!("migrate_update_base", e),
                    }
                }
            }
        }
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            return NO_ACCESS;
        }
        let mut blobs: Vec<(&str, Source<'_>)> = current
            .iter()
            .flat_map(|v| {
                let kept = v.blobs.iter().enumerate();
                kept.map(|(i, n)| (n.as_str(), Source::Kept(v.blob(i))))
            })
            .collect();
        for (name, data) in &self.changes {
            blobs.retain(|(n, _)| n != name);
            if let Some(data) = data {
                blobs.push((name, Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written: usize = blobs
            .iter()
            .map(|(_, s)| match s {
                Source::Data(d) => d.len(),
                Source::Kept(_) => 0,
            })
            .sum();
        if written > MAX_UPDATE {
            save_warning!("submit_update", "update_too_big", UPDATE_TOO_BIG);
            return UPDATE_TOO_BIG;
        }
        let replaced = current
            .as_ref()
            .map_or(0, |v| v.replaced_bytes(&self.changes));
        let root = self.dir.parent().unwrap_or(&self.dir);
        let free = disk_free(root);
        if let Some(hr) = no_room(written as u64, replaced, used_bytes(root), free) {
            return hr;
        }
        let display = self.display.as_deref();
        let display = display.or(current.as_ref().map(|v| v.display.as_str()));
        let Some(number) = current.as_ref().map_or(Some(1), |v| v.highest.checked_add(1)) else {
            return NO_ACCESS;
        };
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            return io_error!("commit_update", e);
        }
        if let Some(old) = &current {
            let _ = std::fs::remove_dir_all(&old.dir);
        }
        S_OK
    }
}

fn legacy_dir(root: &Path, name: &str) -> std::io::Result<Option<PathBuf>> {
    use std::io::{Error, ErrorKind};
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut matched = None;
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().and_then(legacy_name).as_deref() != Some(name) {
            continue;
        }
        let meta = entry.metadata()?;
        if linked(&meta) || !meta.is_dir() || matched.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "invalid or ambiguous legacy save folder",
            ));
        }
        matched = Some(entry.path());
    }
    Ok(matched)
}

fn quarantine_legacy(root: &Path, name: &str, dir: &Path) -> std::io::Result<()> {
    use std::fs;
    use std::io::ErrorKind;

    let Some(old) = legacy_dir(root, name)? else {
        return Ok(());
    };
    let mut has_blob = false;
    for child in fs::read_dir(&old)? {
        if child?.file_name().to_str().and_then(legacy_name).is_some() {
            has_blob = true;
            break;
        }
    }
    if !has_blob {
        return Ok(());
    }
    let mut backup = dir.with_extension("legacy");
    let mut suffix = 0_u64;
    loop {
        match fs::symlink_metadata(&backup) {
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(e),
            Ok(_) => {
                suffix += 1;
                backup = dir.with_extension(format!("legacy.{suffix}"));
            }
        }
    }
    fs::rename(&old, &backup)?;
    Ok(())
}

fn delete(root: &Path, name: &str) -> HRESULT {
    let _saves = saves_lock();
    let dir = container_dir(root, name);
    let committed = match current_named(&dir, name) {
        Ok(version) => version.is_some(),
        Err(e) => return io_error!("load_delete_base", e),
    };
    if let Err(e) = quarantine_legacy(root, name, &dir) {
        return io_error!("quarantine_legacy", e);
    }
    if !committed {
        return S_OK;
    }
    let gone = dir.with_extension("gone");
    let _ = std::fs::remove_dir_all(&gone);
    if let Err(e) = std::fs::rename(&dir, &gone) {
        return io_error!("delete_container", e);
    }
    let _ = std::fs::remove_dir_all(&gone);
    S_OK
}

fn blob_size(bytes: u64) -> Result<u32, HRESULT> {
    u32::try_from(bytes).map_err(|_| {
        save_warning!("blob_size", "size_out_of_range", NO_ACCESS);
        NO_ACCESS
    })
}

fn read_payload(path: &Path, expected: u64) -> Result<Vec<u8>, HRESULT> {
    use std::io::Read;

    let size = blob_size(expected)?;
    let file = std::fs::File::open(path).map_err(|e| io_error!("read_blob", e))?;
    let mut data = Vec::new();
    data.try_reserve_exact(size as usize + 1)
        .map_err(|_| NO_ACCESS)?;
    file.take(expected + 1)
        .read_to_end(&mut data)
        .map_err(|e| io_error!("read_blob", e))?;
    if data.len() != size as usize {
        save_warning!("read_blob", "size_changed", NO_ACCESS);
        return Err(NO_ACCESS);
    }
    Ok(data)
}

fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&c.dir, &c.name)
        .map_err(|e| io_error!("load_read_base", e))?
        .ok_or(BLOB_NOT_FOUND)?;
    read_version(&version, names)
}

fn read_version(
    version: &Version,
    names: Option<Vec<String>>,
) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let read_at = |i, name| {
        let data = read_payload(&version.blob(i), version.blob_sizes[i])?;
        Ok((name, data))
    };
    match names {
        None => version
            .blobs
            .iter()
            .enumerate()
            .map(|(i, name)| read_at(i, name.clone()))
            .collect(),
        Some(names) => names
            .into_iter()
            .map(|name| {
                let i = version
                    .blobs
                    .iter()
                    .position(|b| *b == name)
                    .ok_or(BLOB_NOT_FOUND)?;
                read_at(i, name)
            })
            .collect(),
    }
}

const BLOB: usize = 24;

fn layout(blobs: &[(String, Vec<u8>)], base: usize) -> Result<Vec<u8>, HRESULT> {
    let headers = blobs.len().checked_mul(BLOB).ok_or(NO_ACCESS)?;
    let total = blobs
        .iter()
        .try_fold(headers, |len, (name, data)| {
            len.checked_add(name.len() + 1)?.checked_add(data.len())
        })
        .ok_or(NO_ACCESS)?;
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| NO_ACCESS)?;
    out.resize(headers, 0);
    for (i, (name, data)) in blobs.iter().enumerate() {
        let size = blob_size(data.len() as u64)?;
        let name_at = base + out.len();
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        let data_at = base + out.len();
        out.extend_from_slice(data);
        let entry = &mut out[i * BLOB..(i + 1) * BLOB];
        entry[..8].copy_from_slice(&name_at.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[16..].copy_from_slice(&data_at.to_le_bytes());
    }
    Ok(out)
}

fn names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() {
        return None;
    }
    // SAFETY: the title passes `count` strings.
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    Some(names.iter().map(|&n| text(n).unwrap_or_default()).collect())
}

type This = *const Object;
type ContainerCallback = extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
pub struct ContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: i64,
    pub needs_sync: bool,
}

#[repr(C)]
pub struct BlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

fn report(
    root: &Path,
    keep: impl Fn(&str) -> bool,
    context: *mut c_void,
    callback: ContainerCallback,
) -> usize {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let _saves = saves_lock();
        summaries(root)
            .into_iter()
            .filter(|v| keep(&v.name))
            .map(|v| {
                let modified = std::fs::metadata(v.dir.join(MANIFEST))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                (
                    cstring(&v.name),
                    cstring(&v.display),
                    v.count,
                    v.bytes,
                    modified,
                )
            })
            .collect()
    };
    let count = infos.len();
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !callback(&info, context) {
            break;
        }
    }
    count
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

static INIT_LOGS: AtomicU64 = AtomicU64::new(0);
static ENUM_LOGS: AtomicU64 = AtomicU64::new(0);
static READ_LOGS: AtomicU64 = AtomicU64::new(0);
static SUBMIT_LOGS: AtomicU64 = AtomicU64::new(0);

extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let config_str = text(config);
    let saves = storage::saves_root();
    let result = match saves {
        None => {
            save_warning!("open_provider", "missing_save_root", NO_ACCESS);
            Err(NO_ACCESS)
        }
        Some(saves) => Provider::open(&saves, config_str.as_deref()).map(|p| xasync::bytes(give(p))),
    };
    let hr_hint = if result.is_ok() { S_OK } else { NO_ACCESS };
    log_bounded(&INIT_LOGS, |n| {
        format!(
            "stage=xgamesave_init n={n} sync_on_demand={sync_on_demand} hr=0x{:08x}",
            hr_hint as u32
        )
    });
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .map(|p| xasync::bytes(p.remaining() as i64));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    xasync::finished(block, (&raw const DELETE).cast(), hr)
}
extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast())
}

extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    let count = report(&p.root, |n| n == name, context, callback);
    log_bounded(&ENUM_LOGS, |n| {
        format!("stage=xgamesave_enum n={n} kind=info count={count}")
    });
    S_OK
}

extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    let count = report(&p.root, |_| true, context, callback);
    log_bounded(&ENUM_LOGS, |n| {
        format!("stage=xgamesave_enum n={n} kind=containers count={count}")
    });
    S_OK
}

extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let version = {
        let _saves = saves_lock();
        match current_named(&c.dir, &c.name) {
            Ok(Some(v)) => v,
            Ok(None) => {
                log_bounded(&ENUM_LOGS, |n| {
                    format!("stage=xgamesave_enum n={n} kind=blobs count=0")
                });
                return S_OK;
            }
            Err(e) => {
                save_warning!("enumerate_blobs", e.kind());
                return S_OK;
            }
        }
    };
    let count = version
        .blobs
        .iter()
        .filter(|name| name.starts_with(&prefix))
        .count();
    log_bounded(&ENUM_LOGS, |n| {
        format!("stage=xgamesave_enum n={n} kind=blobs count={count}")
    });
    report_blobs(version, &prefix, context, callback)
}

fn report_blobs(
    version: Version,
    prefix: &str,
    context: *mut c_void,
    callback: BlobCallback,
) -> HRESULT {
    let matches = version
        .blobs
        .into_iter()
        .zip(version.blob_sizes)
        .filter(|(name, _)| name.starts_with(prefix))
        .map(|(name, size)| Ok((name, blob_size(size)?)))
        .collect::<Result<Vec<_>, HRESULT>>();
    let blobs = match matches {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    for (name, size) in blobs {
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => {
            log_bounded(&READ_LOGS, |n| {
                format!("stage=xgamesave_read n={n} mode=sync hr=0x{:08x}", hr as u32)
            });
            return hr;
        }
    };
    let bytes = match layout(&blobs, out as usize) {
        Ok(bytes) => bytes,
        Err(hr) => return hr,
    };
    if out.is_null() || size < bytes.len() {
        return BUFFER_TOO_SMALL;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    log_bounded(&READ_LOGS, |n| {
        format!(
            "stage=xgamesave_read n={n} mode=sync count={} bytes={}",
            blobs.len(),
            bytes.len()
        )
    });
    put(count, blobs.len() as u32)
}

extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => read(c, names(blob_names, count)).and_then(|blobs| layout(&blobs, 0)),
        None => Err(E_INVALIDARG),
    };
    let hr_hint = result.as_ref().err().copied().unwrap_or(S_OK);
    let bytes_hint = result.as_ref().map_or(0, Vec::len);
    log_bounded(&READ_LOGS, |n| {
        format!(
            "stage=xgamesave_read n={n} mode=async bytes={bytes_hint} hr=0x{:08x}",
            hr_hint as u32
        )
    });
    xasync::finished_with(block, (&raw const READ).cast(), result)
}

extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Arc<Update>,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Arc::new(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        })),
    )
}
extern "system" fn close_update(_: This, update: *mut Arc<Update>) {
    take(update);
}

extern "system" fn write_blob(
    _: This,
    update: *mut Arc<Update>,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        save_warning!("write_blob", "update_too_big", UPDATE_TOO_BIG);
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        // SAFETY: the title passes `size` bytes.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    Arc::make_mut(update).changes.push((name, Some(data)));
    S_OK
}

extern "system" fn delete_blob(
    _: This,
    update: *mut Arc<Update>,
    name: *const c_char,
) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            Arc::make_mut(update).changes.push((name, None));
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

extern "system" fn submit_async(
    _: This,
    update: *const Arc<Update>,
    block: *mut AsyncBlock,
) -> HRESULT {
    let identity = (&raw const SUBMIT).cast();
    let Some(snapshot) = get(update).cloned() else {
        return xasync::finished(block, identity, E_INVALIDARG);
    };
    let change_count = snapshot.changes.len();
    log_bounded(&SUBMIT_LOGS, |n| {
        format!("stage=xgamesave_submit n={n} changes={change_count}")
    });
    SAVES.schedule(
        || xasync::pending_status(block, identity),
        move |turn| snapshot.apply(turn),
    )
}
extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast())
}

static VTABLE: Methods<30> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),         // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing::<7> as *const (),         // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing::<10> as *const (),        // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing::<15> as *const (),        // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing::<18> as *const (),        // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing::<27> as *const (),        // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::xgameruntime::QueryApiImpl;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::AtomicUsize;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "atole-xgamesave-{label}-{}-{unique}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn manual_block() -> AsyncBlock {
        let mut queue = null();
        assert_eq!(xasync::XTaskQueueCreate(0, 0, &mut queue), S_OK);
        AsyncBlock {
            queue,
            context: null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    fn finish_queue(block: &mut AsyncBlock) {
        assert_eq!(
            xasync::XTaskQueueTerminate(block.queue, true, null_mut(), None),
            S_OK
        );
        xasync::XTaskQueueCloseHandle(block.queue);
        block.queue = null();
    }

    #[test]
    fn query_api_resolves_xgamesave_pairs() {
        for iid in [PROVIDER, IID_2026] {
            let mut out: *mut c_void = null_mut();
            assert_eq!(QueryApiImpl(&PROVIDER, &iid, &mut out), S_OK);
            assert_eq!(out, (&raw const OBJECT).cast_mut().cast());
        }
    }

    #[test]
    fn container_write_submit_enumerate_read_and_delete() {
        let dir = TempDir::new("roundtrip");
        let provider = Provider::open(&dir.0, Some("cfg")).unwrap();
        let container = provider.container("slot1");

        // Create and submit two blobs synchronously via Update::submit.
        let update = Update {
            name: container.name.clone(),
            dir: container.dir.clone(),
            display: Some("Slot 1".into()),
            changes: vec![
                ("meta".into(), Some(b"hello".to_vec())),
                ("state".into(), Some(b"world!".to_vec())),
            ],
        };
        assert_eq!(update.submit(), S_OK);

        // Enumerate containers.
        extern "system" fn count_containers(info: *const ContainerInfo, ctx: *mut c_void) -> bool {
            // SAFETY: caller passes a live usize counter.
            unsafe {
                let info = &*info;
                assert_eq!(info.blob_count, 2);
                assert_eq!(info.total_size, 11);
                *ctx.cast::<usize>() += 1;
            }
            true
        }
        let mut container_count = 0usize;
        assert_eq!(
            enumerate_containers(
                null(),
                &provider,
                (&raw mut container_count).cast(),
                Some(count_containers)
            ),
            S_OK
        );
        assert_eq!(container_count, 1);

        // Enumerate blobs.
        extern "system" fn count_blobs(_: *const BlobInfo, ctx: *mut c_void) -> bool {
            // SAFETY: test passes &mut blob_count as ctx.
            unsafe { *ctx.cast::<usize>() += 1 };
            true
        }
        let mut blob_count = 0usize;
        assert_eq!(
            enumerate_blobs(
                null(),
                &container,
                null(),
                (&raw mut blob_count).cast(),
                Some(count_blobs)
            ),
            S_OK
        );
        assert_eq!(blob_count, 2);

        // Sync read: small buffer reports BUFFER_TOO_SMALL.
        let mut count = 0u32;
        assert_eq!(
            read_blobs(null(), &container, null(), &mut count, 4, null_mut()),
            BUFFER_TOO_SMALL
        );

        let mut buf = vec![0u8; 256];
        assert_eq!(
            read_blobs(
                null(),
                &container,
                null(),
                &mut count,
                buf.len(),
                buf.as_mut_ptr()
            ),
            S_OK
        );
        assert_eq!(count, 2);

        // Async read + BUFFER_TOO_SMALL retry.
        let mut block = manual_block();
        assert_eq!(read_async(null(), &container, null(), 0, &mut block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut block, true), S_OK);
        let mut async_count = 0u32;
        assert_eq!(
            read_result(null(), &mut block, 4, buf.as_mut_ptr(), &mut async_count),
            BUFFER_TOO_SMALL
        );
        assert_eq!(
            read_result(
                null(),
                &mut block,
                buf.len(),
                buf.as_mut_ptr(),
                &mut async_count
            ),
            S_OK
        );
        assert_eq!(async_count, 2);
        finish_queue(&mut block);

        // Async submit and read back updated blob.
        let mut update_ptr: *mut Arc<Update> = null_mut();
        assert_eq!(
            create_update(null(), &container, null(), &mut update_ptr),
            S_OK
        );
        assert_eq!(
            write_blob(null(), update_ptr, c"meta".as_ptr(), b"updated".as_ptr(), 7),
            S_OK
        );
        assert_eq!(delete_blob(null(), update_ptr, c"state".as_ptr()), S_OK);
        let mut submit_block = manual_block();
        assert_eq!(submit_async(null(), update_ptr, &mut submit_block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut submit_block, true), S_OK);
        assert_eq!(submit_result(null(), &mut submit_block), S_OK);
        finish_queue(&mut submit_block);
        close_update(null(), update_ptr);

        assert_eq!(
            read(&container, None).unwrap(),
            vec![("meta".to_string(), b"updated".to_vec())]
        );

        // Delete container.
        assert_eq!(delete(&provider.root, "slot1"), S_OK);
        let mut after = 0usize;
        assert_eq!(
            enumerate_containers(
                null(),
                &provider,
                (&raw mut after).cast(),
                Some(count_containers)
            ),
            S_OK
        );
        assert_eq!(after, 0);
    }

    #[test]
    fn bad_newer_version_falls_back_to_last_complete_save() {
        let dir = TempDir::new("recover");
        let slot = container_dir(&dir.0, "test");
        commit(&slot, 1, "test", "", &[("cp", Source::Data(b"good"))]).unwrap();
        std::fs::create_dir(slot.join("v2")).unwrap();
        std::fs::write(slot.join("v2/manifest"), b"torn").unwrap();
        let c = Container {
            name: "test".into(),
            dir: slot.clone(),
        };
        assert_eq!(read(&c, None).unwrap()[0].1, b"good");
        let update = Update {
            name: "test".into(),
            dir: slot.clone(),
            display: None,
            changes: vec![("cp".into(), Some(b"next".to_vec()))],
        };
        assert_eq!(update.submit(), S_OK);
        assert!(slot.join("v3/manifest").is_file());
        assert_eq!(read(&c, None).unwrap()[0].1, b"next");
    }

    #[test]
    fn valid_container_rules_match_spec() {
        assert!(valid_container("slot_1"));
        assert!(valid_container("dir/save-01.bin"));
        assert!(!valid_container(""));
        assert!(!valid_container("bad."));
        assert!(!valid_container("a..b"));
        assert!(!valid_container("has space"));
    }
}

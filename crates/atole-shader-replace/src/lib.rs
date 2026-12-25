//! Our own compiled shaders in place of the translator's output, chosen by
//! the title program's hash (the binding contract: `shaders/replace/README.md`).
//!
//! Ported from `refs/vodka` v0.9.2 `crates/larp-gpu/src/shader_replace.rs`
//! (loader, sidecar validators, promotion contract and normalization) and
//! `refs/pascalvodka` `crates/larp-gpu/src/shader_replace.rs` (no-DXR miss
//! forms, `<hash>.<stage>.miss.dxil`).
//!
//! The runtime talks to this crate through a [`Replacements`] instance. The
//! caller usually keeps one in its state; nothing here is a process-global
//! `OnceLock`, so tests and multiple folders cannot interfere with each other.
//!
//! # Simplifications relative to upstream
//! - No `tracing`: warnings become returned reasons ([`ApplyOutcome::Refused`])
//!   or counters ([`ReplaceCounts`]). The library does not print.
//! - No NVIDIA `-Od` sidecar lookup (`shadow_od`), no `rrraw` hook, no vendor
//!   descriptor/sampler module. [`Replacements::active`] keeps the portable
//!   `promote_bindings_enabled`, FACE_RIG and packaged-road checks only.
//! - `host::on_wine()` is fixed to `false` (this runtime does not run under
//!   Wine/WineD3D); FACE_RIG therefore requires the caller's host checks to
//!   pass on native Windows, which means it is currently inactive.
//! - `road_supported(..., whole_bias)` is called with `whole_bias = false`:
//!   the packaged road replacement whose digest matches [`ROADS`] is refused
//!   here because the host does not track an upscaler bias split.
//! - Guarded shaders (`atole_amd_fallback::is_guarded_shader`) are gated by
//!   [`ApplyOptions::guarded_allowed`]; a Vega 8 / GCN 5 no-DXR caller passes
//!   `false`, so those 13 compute replacements are left out.
//! - No-DXR policy ([`ApplyOptions::no_dxr`]): a replacement that declares
//!   structure views (`.views`) or the view heap (`heap`) requires its miss
//!   form (`<hash>.<stage>.miss.dxil`). Without one it is refused with
//!   `"needs miss form"` and the translation stays in use (pascalvodka
//!   behavior). With one, the miss DXIL and its bindings are used without
//!   adding structure views or the heap bit, and [`ApplyOutcome::Replaced`]
//!   reports `miss: true` (counted in [`ReplaceCounts::missed`]).
//! - Retired replacements are still loaded (so `len()` counts the folder's
//!   usable containers), but [`Replacements::active`] and therefore `has`,
//!   `apply` and `without_translation` never select them.
//!
//! The folder holds `<hash>.<stage>.dxil`: the 16 lower-case hex digits the
//! layer prints for a program, and `vertex`, `pixel`, `compute` or `mesh`.
//! Only the code is replaced: the translation still runs (or comes from the
//! shader cache) and its [`HostShader`] is kept, its `dxil` swapped for the
//! file's bytes. Beside a container, `<hash>.<stage>.views`, `.interface`,
//! `.cbvs`, `.srvs`, `.tsrvs` and `.tuavs` sidecars are validated and read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use larp_shader::emit::sites::{RTAS_VIEWS, SLOT_RT_COUNTS, SLOT_RTAS, USER_RTAS, is_rtas_slot};
use larp_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES, StaticSampler, USER_DATA_SPACE,
    USER_GROUP_BASE, UserData,
};
use larp_shader::{Container, DxilProgram, FourCC, HwStage, NativeProgram, ResourceType, RootType, ShaderKind};

/// The root UAV `u<SLOT_POOL> space1` of a replacement that declares positions:
/// the pool of the bottom levels' triangle positions, read only.
/// Mirrors `refs/vodka` `crates/larp-gpu/src/rt.rs::SLOT_POOL`.
pub const SLOT_POOL: u8 = 254;
/// The root UAV `u<SLOT_INSTANCES + k> space1`: the instance array of the top
/// level bound at `t<SLOT_RTAS + k>` (in the pool, read only), beside structure
/// view `k`. Mirrors `rt.rs::SLOT_INSTANCES`.
pub const SLOT_INSTANCES: u8 = SLOT_RTAS;
/// Dword offset in the counters buffer (`SLOT_RT_COUNTS`) where a replacement
/// that reads positions writes its counters (`rt.rs::POSITION_COUNTS_AT`).
pub const POSITION_COUNTS_AT: u32 = 34000 / 4;

/// Re-exported breakable-glass prepass hash (`cad3ecfdcdcf2a7d`).
pub const GLASS_PREPASS_HASH: &str = atole_amd_fallback::GLASS_PREPASS_HASH;

/// Owner-data switches for selecting and applying a replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApplyOptions {
    /// Host has no hardware DXR (`raytracing_tier < 1.1`): replacements that
    /// declare structure views or the view heap need a `.miss.dxil` form.
    pub no_dxr: bool,
    /// Allow the 13 guarded compute replacements. Vega 8 / GCN 5 passes
    /// `false`.
    pub guarded_allowed: bool,
}

/// Result of [`Replacements::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The replacement was put in place; `miss` records the `"miss"` form.
    Replaced { path: PathBuf, miss: bool },
    /// A usable file was selected but rejected for this host/program; the
    /// translation is left untouched. `refused` was incremented.
    Refused(String),
    /// No usable replacement for this hash/stage (absent, policy-inactive or
    /// guarded shader not allowed). Counters are unchanged.
    NotPresent,
}

/// Wave lane size a DXIL container's `PSV0` requires from the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveRequirement {
    /// `PSV0` is absent or asks for no specific wave size.
    Unspecified,
    /// `PSV0` requires 32-lane waves (for example a `[WaveSize(32)]` file).
    Wave32,
    /// `PSV0` requires 64-lane waves.
    Wave64,
}

/// Reason returned by [`Replacements::apply`] when a wave32-only replacement
/// is selected on a host that cannot run 32-lane waves.
pub const WAVE32_UNSUPPORTED_REASON: &str = "wave32-only replacement on a wave64 host";

/// Reads the wave size requirement from a replacement container's `PSV0`
/// runtime info (`WaveSizeMin`/`WaveSizeMax` at byte offsets 16/20 of the
/// runtime info payload). Malformed containers report
/// [`WaveRequirement::Unspecified`] and never panic.
pub fn replacement_wave_requirement(bytes: &[u8]) -> WaveRequirement {
    let Ok(container) = Container::parse(bytes) else {
        return WaveRequirement::Unspecified;
    };
    let Some(part) = container.part(FourCC::PSV0) else {
        return WaveRequirement::Unspecified;
    };
    let psv = part.data;
    let Some(size_bytes) = psv.get(0..4) else {
        return WaveRequirement::Unspecified;
    };
    let info_size = u32::from_le_bytes(size_bytes.try_into().expect("4 bytes")) as usize;
    // The wave fields occupy bytes 16..24 of the runtime info.
    if info_size < 24 {
        return WaveRequirement::Unspecified;
    }
    let Some(info_end) = 4usize.checked_add(info_size) else {
        return WaveRequirement::Unspecified;
    };
    if info_end > psv.len() {
        return WaveRequirement::Unspecified;
    }
    let info = &psv[4..info_end];
    let min = u32::from_le_bytes([info[16], info[17], info[18], info[19]]);
    let max = u32::from_le_bytes([info[20], info[21], info[22], info[23]]);
    if min == 32 || max == 32 {
        WaveRequirement::Wave32
    } else if min == 64 || max == 64 {
        WaveRequirement::Wave64
    } else {
        WaveRequirement::Unspecified
    }
}

/// Whether a replacement whose selected bytes are `bytes` may run on a host
/// with the given wave32 capability. Wave32-only NVIDIA-semantics
/// replacements are refused on wave64-only hosts so the translator's own
/// wave64-compatible translation stays in use.
fn replacement_allowed_on_host(bytes: &[u8], wave32_supported: bool) -> bool {
    wave32_supported || replacement_wave_requirement(bytes) != WaveRequirement::Wave32
}

/// Counters maintained per [`Replacements`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplaceCounts {
    /// Programs replaced with [`Replacements::apply`].
    pub replaced: u64,
    /// Files refused while reading the folder or when applying a program.
    pub refused: u64,
    /// Files for programs that do not translate and have no `.interface`.
    pub untranslated: u64,
    /// Programs replaced using their miss form (a subset of `replaced`).
    pub missed: u64,
}

/// The stages a replacement can be for, as the layer names them.
const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// The layer's name of a translated program's stage.
pub fn stage_name(stage: HwStage) -> Option<&'static str> {
    match stage {
        HwStage::Vs => Some("vertex"),
        HwStage::Ps => Some("pixel"),
        HwStage::Cs => Some("compute"),
        HwStage::Ms => Some("mesh"),
        _ => None,
    }
}

/// A resource bound by register, as `PSV0` lists it.
#[derive(Debug, Clone, Copy)]
struct Binding {
    /// PSV resource type: 1 sampler, 2 CBV, 3 to 5 SRV (typed, raw,
    /// structured), 6 to 9 UAV (the same, and structured with a counter).
    kind: u32,
    space: u32,
    lower: u32,
    upper: u32,
    /// DXIL resource kind (dimension), present in PSV0 version 1 and later.
    resource_kind: Option<u32>,
}

/// DXIL's resource kind of a `RaytracingAccelerationStructure`.
const KIND_STRUCTURE: u32 = 16;

impl Binding {
    fn structure(&self) -> bool {
        self.resource_kind == Some(KIND_STRUCTURE)
    }

    /// The low seven bits of a sidecar shape use DXIL ResourceKind values.
    /// PSV0 does not encode the unsigned-view flag. Older records without a
    /// dimension can only establish the raw/typed distinction.
    fn matches_shape(&self, shape: u8) -> bool {
        let dimension = shape & 0x7f;
        (self.kind == 4) == (dimension == 11)
            && self.resource_kind.is_none_or(|k| k == u32::from(dimension))
    }
}

/// A structure view a replacement declares: the host top level bound at
/// `t<SLOT_RTAS + k> space1` is the one the title's view names that begins
/// at dword `dword` of the descriptor table at root parameter `slot`, as the
/// translation of a substituted walk declares it (`emit::sites`: root SRV
/// `SLOT_RTAS + k` and a user-data dword of kind `USER_RTAS + k` naming the
/// table and dword, which the shader does not read).
///
/// With `positions` (the word after the dword): also the root UAVs
/// `u<SLOT_INSTANCES + k> space1`, the instance array of that top level,
/// `u<SLOT_POOL> space1`, the pool of the bottom levels' copies of their
/// triangles' positions, and `u<SLOT_RT_COUNTS> space1`, the counters the
/// replacement adds to, all read only but the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    k: u8,
    slot: u8,
    dword: u32,
    positions: bool,
}

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (class, what) = match self.kind {
            4 if self.structure() => ('t', "ray-tracing structure"),
            1 => ('s', "sampler"),
            2 => ('b', "constant buffer"),
            3 => ('t', "typed SRV"),
            4 => ('t', "raw SRV"),
            5 => ('t', "structured SRV"),
            6 => ('u', "typed UAV"),
            7 => ('u', "raw UAV"),
            8 => ('u', "structured UAV"),
            9 => ('u', "structured UAV with a counter"),
            _ => ('?', "resource of unknown type"),
        };
        write!(f, "{what} {class}{}", self.lower)?;
        if self.upper != self.lower {
            write!(f, "..{}", self.upper)?;
        }
        write!(f, " space{}", self.space)
    }
}

/// A replacement filename's 16 lowercase hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ReplacementHash(u64);

impl ReplacementHash {
    fn parse(hash: &str) -> Option<Self> {
        if hash.len() != 16 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        u64::from_str_radix(hash, 16).ok().map(Self)
    }
}

impl std::fmt::Display for ReplacementHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

type ReplacementKey = (ReplacementHash, &'static str);

// PSV0 identifies the host registers but cannot tell us which guest entry
// belongs in each one. These are source inputs, available even when building
// this crate alone, before the application's DXC pass. Compare parsed values
// so line endings and comments do not affect runtime selection.
macro_rules! promotion_contract {
    ($stem:literal) => {
        ($stem, [
            include_str!(concat!("../../../shaders/replace/", $stem, ".cbvs")),
            include_str!(concat!("../../../shaders/replace/", $stem, ".srvs")),
            include_str!(concat!("../../../shaders/replace/", $stem, ".tsrvs")),
            include_str!(concat!("../../../shaders/replace/", $stem, ".tuavs")),
        ])
    };
}

const PROMOTIONS: &[(&str, [&str; 4])] = &[
    promotion_contract!("2dc364df5d3278b8.compute"),
    promotion_contract!("34fb51b8a0312e82.compute"),
    promotion_contract!("940c2635dc1312f4.compute"),
    promotion_contract!("f0c91b4d2578f5bf.compute"),
];

/// A usable file of the folder.
struct File {
    path: PathBuf,
    /// The container, its digest set if the file's did not match.
    bytes: Vec<u8>,
    /// Whether the file's digest was wrong (zero: compiled without
    /// validation) and was set.
    digest_set: bool,
    bindings: Vec<Binding>,
    /// The structure views its `.views` file declares (none without one).
    views: Vec<View>,
    /// Its `.views` file has a `heap` line: it picks structures from the view heap.
    heap: bool,
    /// Native root CBVs declared by `<hash>.<stage>.cbvs`: `(b_reg, table_slot, entry)`.
    cbvs: Vec<(u8, u8, u32)>,
    /// Native root SRVs declared by `<hash>.<stage>.srvs`: `(t_reg, table_slot, entry, max_bytes)`.
    srvs: Vec<(u8, u8, u32, u32)>,
    /// User-data dword index for `USER_PROMOTED_SRV_SHIFTS` declared by `.srvs` or `.tsrvs`.
    srv_shift_dword: Option<u32>,
    /// Tier-3 1-DWORD descriptor-table SRVs declared by `<hash>.<stage>.tsrvs`:
    /// `(t_reg, table_slot, entry, encoded_shape)` in `PROMOTED_TABLE_SRV_SPACE`.
    tsrvs: Vec<(u8, u8, u32, u8)>,
    /// Optional `shift <dword>` declared by `.tsrvs` when `.srvs` is absent.
    tsrv_shift_dword: Option<u32>,
    /// 1-DWORD descriptor-table texture UAVs declared by
    /// `<hash>.<stage>.tuavs`: `(u_reg, table_slot, entry, encoded_shape)` in
    /// `PROMOTED_TABLE_SRV_SPACE` (`HostShader::promoted_table_uavs`).
    tuavs: Vec<(u8, u8, u32, u8)>,
    /// Its `.interface` file, for a program that does not translate.
    interface: Option<Interface>,
    /// Its miss form, `<hash>.<stage>.miss.dxil`: the same program with every
    /// trace a miss and no structure bound, taken in its place under
    /// `no_dxr` (cards that make no structures).
    miss: Option<MissForm>,
}

/// A replacement's miss form ([`File::miss`]).
struct MissForm {
    path: PathBuf,
    bytes: Vec<u8>,
    digest_set: bool,
    bindings: Vec<Binding>,
}

impl File {
    /// Older updaters copied the DXIL but skipped promotion declarations. Check
    /// each register before selecting a replacement or hashing it into the manifest.
    fn missing_promotion(&self) -> Option<&Binding> {
        use larp_shader::emit::{PROMOTED_CBV_BASE, PROMOTED_SRV_BASE, PROMOTED_TABLE_SRV_SPACE};

        fn covered(first: u32, last: u32, has: impl Fn(u8) -> bool) -> bool {
            (first..=last).all(|r| u8::try_from(r).is_ok_and(&has))
        }

        self.bindings.iter().find(|b| {
            match (b.space, b.kind) {
                (ROOT_CBV_SPACE, 2) => {
                    !covered(b.lower.max(PROMOTED_CBV_BASE.into()), b.upper, |r| self.cbvs.iter().any(|v| v.0 == r))
                }
                // Higher slots are reserved for structures and the host's own tables.
                (ROOT_CBV_SPACE, 4) if !b.structure() => {
                    let first = b.lower.max(PROMOTED_SRV_BASE.into());
                    let last = b.upper.min(u32::from(SLOT_RTAS) - 1);
                    !covered(first, last, |r| self.srvs.iter().any(|v| v.0 == r))
                }
                (PROMOTED_TABLE_SRV_SPACE, 3 | 4) => {
                    !covered(b.lower, b.upper, |r| {
                        self.tsrvs.iter().any(|&(t, _, _, shape)| t == r && b.matches_shape(shape))
                    })
                }
                (PROMOTED_TABLE_SRV_SPACE, 6) => !covered(b.lower, b.upper, |r| {
                    self.tuavs.iter().any(|&(u, _, _, shape)| u == r && b.matches_shape(shape))
                }),
                (PROMOTED_TABLE_SRV_SPACE, 5 | 7..=9) => true,
                _ => false,
            }
        })
    }

    /// Both sets of raw biases share one user-data dword. The root fields
    /// grow from bit 0 and the table fields from bit 30, indexed by register
    /// even if some registers are unused (pipeline::host and draw).
    fn validate_shifts(&self) -> Result<(), String> {
        use larp_shader::emit::PROMOTED_SRV_BASE;
        if let (Some(root), Some(table)) = (self.srv_shift_dword, self.tsrv_shift_dword)
            && root != table
        {
            return Err(format!(".srvs and .tsrvs disagree on shift dword ({root} vs {table})"));
        }
        for &(t, _, _, shape) in &self.tsrvs {
            if shape != 11 {
                continue;
            }
            if self.srv_shift_dword.or(self.tsrv_shift_dword).is_none() {
                return Err("raw table SRV without a shift dword".to_owned());
            }
            let root = PROMOTED_SRV_BASE + (15 - t);
            if self.srvs.iter().any(|s| s.0 == root) {
                return Err(format!("t{root} space1 and raw t{t} space2 use the same shift bits"));
            }
        }
        Ok(())
    }

    fn validate_contract(&self) -> Result<(), String> {
        let stem = self.path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let Some((_, [cbvs, srvs, tsrvs, tuavs])) = PROMOTIONS.iter().find(|(name, _)| *name == stem) else {
            return Ok(());
        };
        let (shift, roots) = srvs_of(srvs)?;
        let (table_shift, tables) = tsrvs_of(tsrvs)?;
        if self.cbvs != cbvs_of(cbvs)? || self.srvs != roots || self.srv_shift_dword != Some(shift)
            || self.tsrvs != tables || self.tsrv_shift_dword != table_shift || self.tuavs != tuavs_of(tuavs)?
        {
            return Err("promotion declarations differ from the bundled shader".to_owned());
        }
        Ok(())
    }

    fn validate_sidecars(&self, bundled: bool) -> Result<(), String> {
        use larp_shader::emit::PROMOTED_TABLE_SRV_SPACE;
        if let Some(binding) = self.missing_promotion() {
            return Err(format!("missing or incompatible binding sidecar for {binding}"));
        }
        self.validate_shifts()?;
        if !bundled {
            return Ok(());
        }
        self.validate_contract()?;
        // Also check the reverse direction. An older DXIL with new sidecars
        // must not acquire bindings it never used. Custom packs may declare
        // extra views or leave their declaration to the translation.
        let bound = |space, kind, reg: u8| {
            self.bindings.iter().any(|b| {
                b.space == space && b.kind == kind && (b.lower..=b.upper).contains(&u32::from(reg))
            })
        };
        if self.cbvs.iter().any(|b| !bound(ROOT_CBV_SPACE, 2, b.0))
            || self.srvs.iter().any(|t| !bound(ROOT_CBV_SPACE, 4, t.0))
            || self.tsrvs.iter().any(|t| !bound(PROMOTED_TABLE_SRV_SPACE, if t.3 == 11 { 4 } else { 3 }, t.0))
            || self.tuavs.iter().any(|u| !bound(PROMOTED_TABLE_SRV_SPACE, 6, u.0))
        {
            return Err("binding sidecar declares a register absent from the DXIL".to_owned());
        }
        for k in 0..RTAS_VIEWS {
            let slot = u32::from(SLOT_RTAS + k);
            let required = self.bindings.iter().any(|b| {
                b.space == ROOT_CBV_SPACE && b.structure() && (b.lower..=b.upper).contains(&slot)
            });
            if required != self.views.iter().any(|v| v.k == k) {
                return Err(format!("missing or incompatible .views declaration for t{slot}"));
            }
        }
        Ok(())
    }

    fn uses_promoted_bindings(&self) -> bool {
        !self.cbvs.is_empty()
            || !self.srvs.is_empty()
            || !self.tsrvs.is_empty()
            || !self.tuavs.is_empty()
    }
}

// iws322112 via lucasreis1 (vodka-rdna #51) and m0rsec (VODKA #1192,
// RX 7900 GRE on RADV). The portable CS_FormulaOperation uses the
// null slot and shared constant-buffer view from view_heap_layout.hlsli.
const FACE_RIG: ReplacementKey = (ReplacementHash(0x0aa7_9340_9479_4dbf), "compute");

fn face_rig_supported(amd: bool, wine: bool, wave: u32, null: u32, heap_view: u32) -> bool {
    amd && wine && wave == 64 && null == 999_999 && heap_view == 606_783
}

/// The bundled pixel programs that read a road's normal maps without the
/// title's upscaler bias (#4431, #5267), by the digest in their container.
/// They hold the portable view heap's slots as constants (like most of the
/// folder, see `view_heap_layout.hlsli`) and are right only where the material
/// samplers carry that bias whole. A file of the player's own has another
/// digest and is always used.
///
/// This runtime has no upscaler-bias tracking, so [`Replacements::active`]
/// passes `whole_bias = false` to [`road_supported`] and always refuses the
/// packaged road file; a player's own replacement with a different digest is
/// still used.
const ROADS: &[(ReplacementKey, [u8; 16])] = &[
    ((ReplacementHash(0xd4f7_cbbb_f181_e452), "pixel"), [
        0x36, 0xd5, 0xfa, 0x16, 0x4c, 0x68, 0xb0, 0x8f, 0x98, 0x6c, 0x51, 0xf0, 0x30, 0xb8, 0x62, 0x65,
    ]),
];

fn packaged_road(key: ReplacementKey, bytes: &[u8]) -> bool {
    ROADS.iter().any(|(road, digest)| *road == key && bytes.get(4..20) == Some(digest))
}

/// The slots are 0 and 1 in an offline translation told no layout: it keeps the
/// translation. A lookup never asks the card (`larp translate` has none open).
/// The game settles the slots before its first (`Shader::translated_slow`).
fn road_supported(null: u32, heap_view: u32, whole_bias: bool) -> bool {
    null == 999_999 && heap_view == 606_783 && whole_bias
}

// #4902: pre-v0.9.0 replacements share an 8-bit tile column with the old
// translator. Refuse only known binaries, so custom wide-tile builds still
// work. Size is a cheap filter, never evidence without the full BLAKE3 digest.
// v0.8.1 writer, readers and both shadow variants, then two older writers.
const LEGACY_TILE_DXIL: &[(usize, &str)] = &[
    (300_020, "5fe06ae9c0a0377c5e9d692313bcf571d71ebe325af4b6150d550f23f230f17a"), // 1250dc0656b3c091
    (40_456, "b25889e0dae4ea5b09da4c32b3a8eb015fda98d7c4005afdcf25750d08d9c86c"), // 17829ac71aab4e8d
    (40_636, "03cea6971f8412b576b323b0c4b965f6e5ecf61cc73e3813fef27e65cd3347cb"), // 191ecaed66eea3b1
    (289_836, "1c8aa6fe2cd28629dc37f747275d893654261acb493363c663e113e4abee5158"), // 221925bf9ed4e06e
    (206_220, "0d4d4bde8430c2f8f64155a24fa78ed4834c77853af6610e9c63e4d4245cb4e5"), // 22f3f0f74693bff9
    (200_448, "0ad8cf4981adeb2674a77f2f0956c93a53972cc02dec5276d2b7fda75f855528"), // 534b3645dd344ab2
    (245_936, "90634740da783dd9c086d9894b7b5ed975f6578172e0dc5ee5c614bd60243a77"), // 693d1d787d4a22eb
    (333_200, "e76243686274626c9c66bffeced1221ae5a1a80c4d8e3bbbb16120370f513144"), // 7ec122fc9eedf367
    (219_156, "a41160ef01a098a5fdf4193136fae6da8cc9dbb6d5deb4193b6dd2ec2b52998b"), // 813783478ebb80e6
    (30_476, "2d5934c1f54dc3d05342cbff557f9ec00a45808862f93ce0261cec921cd179fa"),   // a1b20bc47e3c9597
    (243_600, "0f3ee7c5a76226881e06a2c9b3eb5d86b2c3f08b6c66bade73cf3fa7c3ebf27a"), // a41f0b553a07e79d
    (42_268, "b2324d3152a35aec70ce801bae34ffdb52feb93ebbac4b4113fe7d5946c22787"),  // afeea48bbb9913ad
    (12_556, "1aff90e87cb39848472d20bba7fd0a6dcb4b37c489a092626a3a2b4d4d9a614c"),  // b8f3f7979d6bbc50
    (31_552, "f9490cf2c43ba8e80336bd4de589f1d0d294c3cae8d115efe54c9b52817815b6"),  // e8c962358d862e3f
    (279_560, "d0b0f5d4e3003c24f989b831f47c7cf28bb7b8be35280ca871e4f6b3b1c343ab"), // fb515ca95d694c18
    (327_640, "3ff0d9f8a2da491ad60b28ee50d1464c89e0e95e8d1817621178370996a4f918"), // ffd9788ba9fec033
    (113_784, "c1c10edf3a19db0a4be9cf2f7dbe5873ebda73615196d6825b6da6119ecbef5d"),  // nvidia-od/191ecaed66eea3b1
    (12_584, "3a6e1934f002089ab1c246c7460138757cd4c3989649a34a595bba84046d8eed"),   // b8f3f7979d6bbc50 (larp-60fps)
    (12_540, "2327e32c3b4c18f732164daf305e0bdccce16985ef313505f31c81bcde8b61b5"),  // heap-2097152/b8f3f7979d6bbc50 (LarpCity 1.3.1)
];

fn legacy_tile_dxil(bytes: &[u8]) -> bool {
    LEGACY_TILE_DXIL.iter().any(|&(size, digest)| {
        bytes.len() == size && blake3::hash(bytes).to_hex().as_str() == digest
    })
}

/// What `<hash>.<stage>.interface` declares, one per line (`#` begins a comment):
/// - `user <index> group-base`: user-data dword `index` is the number of the first thread
///   group in x (`USER_GROUP_BASE`), which a dispatch in parts sets;
/// - `strides`: the root SRV `t<SLOT_STRIDES> space1`, the stride table of the view heap's
///   buffer views, which also has those views made ready for the dispatch;
/// - `sampler <n> <w0> <w1> <w2> <w3> [compare]`: the immediate sampler `s<n> space0`, the
///   console's four sampler words in hex (a comparison sampler with `compare`), `n` from 0
///   without gaps.
///
/// The rest of the interface is the console layout's (see [`without_translation`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Interface {
    group_base: Option<u32>,
    strides: bool,
    samplers: Vec<([u32; 4], bool)>,
}

impl Interface {
    fn parse(text: &str) -> Result<Self, String> {
        let mut f = Interface::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let bad = |what: &str| format!("line {}: {what}", n + 1);
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                ["user", index, "group-base"] => {
                    let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                    if f.group_base.replace(index).is_some() {
                        return Err(bad("the group base declared twice"));
                    }
                }
                ["strides"] => f.strides = true,
                ["sampler", at, w @ ..] if (4..=5).contains(&w.len()) => {
                    let at: usize = at.parse().map_err(|_| bad("not a decimal sampler number"))?;
                    if at != f.samplers.len() {
                        return Err(bad(&format!("sampler {at} where s{} comes next", f.samplers.len())));
                    }
                    let compare = match w.get(4) {
                        None => false,
                        Some(&"compare") => true,
                        Some(_) => return Err(bad("the word after the sampler's four is not `compare`")),
                    };
                    let mut words = [0u32; 4];
                    for (k, word) in w[..4].iter().enumerate() {
                        words[k] = u32::from_str_radix(word.trim_start_matches("0x"), 16)
                            .map_err(|_| bad("a sampler word that is not hex"))?;
                    }
                    f.samplers.push((words, compare));
                }
                _ => {
                    return Err(bad(
                        "not `user <index> group-base`, `strides` or `sampler <n> <four hex words> [compare]`",
                    ));
                }
            }
        }
        Ok(f)
    }
}

/// The usable file for program `hash` of `stage`.
fn stage_key(hash: &str, stage: &str) -> Option<(ReplacementKey, ShaderKind)> {
    let stage = STAGES.iter().find(|s| s.0 == stage)?;
    Some(((ReplacementHash::parse(hash)?, stage.0), stage.1))
}

/// Whether `hash` is one of the 13 guarded compute replacements that require
/// [`ApplyOptions::guarded_allowed`].
pub fn is_guarded_shader(hash: &str) -> bool {
    atole_amd_fallback::is_guarded_shader(hash)
}

fn hash_token_matches(candidate: &str, expected: &str) -> bool {
    candidate
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|token| token.eq_ignore_ascii_case(expected))
}

/// Whether `hash` names the breakable-glass alpha prepass (`cad3ecfdcdcf2a7d`),
/// which the caller omits at pipeline level on AMD hosts without the glass
/// prepass allowed (Vega 8 / GCN 5 default: `policy.glass_prepass == false`).
pub fn is_glass_prepass_hash(hash: &str) -> bool {
    hash_token_matches(hash, GLASS_PREPASS_HASH)
}

/// Loaded shader replacements and their per-instance counters.
pub struct Replacements {
    files: HashMap<ReplacementKey, File>,
    replaced: AtomicU64,
    refused: AtomicU64,
    untranslated_files: AtomicU64,
    missed: AtomicU64,
    /// The programs whose replacement in use picks structures from the view
    /// heap, by hash (`heap_structures`).
    heap: std::sync::Mutex<Vec<ReplacementHash>>,
}

impl Replacements {
    /// Reads and validates `dir`. `bundled` enforces the strict rules for a
    /// release/embedded folder (a wrong container digest is refused and the
    /// promotion contract is checked); a custom folder fixes up a wrong digest
    /// instead.
    pub fn load(dir: &Path, bundled: bool) -> Result<Self, String> {
        read(dir, bundled)
    }

    /// Loads the default folder, in order:
    /// 1. `ATOLE_SHADER_REPLACE` or `LARP_SHADER_REPLACE` when set (custom,
    ///    loaded with `bundled = false`);
    /// 2. the compile-time embedded folder (`ATOLE_BUILTIN_SHADER_REPLACE`,
    ///    compiled by `build.rs` into `OUT_DIR/shader-replace`);
    /// 3. `<executable dir>/shader-replace`;
    /// 4. `<executable dir>/../../shader-replace` (build-tree layout).
    pub fn load_default() -> Result<Self, String> {
        for var in ["ATOLE_SHADER_REPLACE", "LARP_SHADER_REPLACE"] {
            if let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                return Self::load(&PathBuf::from(value), false);
            }
        }
        let builtin = PathBuf::from(env!("ATOLE_BUILTIN_SHADER_REPLACE"));
        let mut looked = vec![builtin.clone()];
        if builtin.is_dir() {
            return Self::load(&builtin, true);
        }
        if let Ok(exe) = std::env::current_exe() {
            let at = exe.parent().unwrap_or(Path::new("."));
            let mut candidates = vec![at.join("shader-replace")];
            if let Some(parent) = at.parent().and_then(Path::parent) {
                candidates.push(parent.join("shader-replace"));
            }
            for dir in candidates {
                looked.push(dir.clone());
                if dir.is_dir() {
                    return Self::load(&dir, true);
                }
            }
        }
        let looked: Vec<String> = looked.iter().map(|p| p.display().to_string()).collect();
        Err(format!(
            "no replacement shaders: none of these folders exists: {} \
             (ATOLE_SHADER_REPLACE/LARP_SHADER_REPLACE names another)",
            looked.join(", ")
        ))
    }

    /// Number of usable files loaded from the folder.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether no usable files were loaded.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Counters since this instance loaded the folder.
    pub fn counts(&self) -> ReplaceCounts {
        ReplaceCounts {
            replaced: self.replaced.load(Relaxed),
            refused: self.refused.load(Relaxed),
            untranslated: self.untranslated_files.load(Relaxed),
            missed: self.missed.load(Relaxed),
        }
    }

    /// Active file lookup shared by `has` and `apply`: static host checks
    /// (promotions, FACE_RIG, packaged road) and guarded-shader policy.
    fn file<'a>(&'a self, hash: &str, stage: &str, opts: &ApplyOptions) -> Option<&'a File> {
        let (key, _) = stage_key(hash, stage)?;
        if atole_amd_fallback::is_guarded_shader(hash) && !opts.guarded_allowed {
            return None;
        }
        self.active(key)
    }

    /// Static host checks. NVIDIA `-Od`, `rrraw`, wine and whole-bias policy
    /// are not ported: `wine = false` and `whole_bias = false`.
    fn active(&self, key: ReplacementKey) -> Option<&File> {
        let base = self.files.get(&key)?;
        if base.path.file_name().and_then(|n| n.to_str()).is_some_and(retired) {
            return None;
        }
        if base.uses_promoted_bindings() && !larp_shader::emit::promote_bindings_enabled() {
            return None;
        }
        if key == FACE_RIG
            && !face_rig_supported(
                larp_shader::emit::host_is_amd(),
                false,
                larp_shader::emit::host_max_wave(),
                larp_shader::emit::view_heap_limit(),
                larp_shader::emit::heap_view_slot(),
            )
        {
            return None;
        }
        if packaged_road(key, &base.bytes)
            && !road_supported(
                larp_shader::emit::view_heap_limit(),
                larp_shader::emit::heap_view_slot(),
                false,
            )
        {
            return None;
        }
        Some(base)
    }

    /// Whether the folder has a usable replacement for `hash` of `stage`
    /// under `opts`. For `no_dxr`, a file that declares views/heap counts as
    /// usable only when its miss form exists.
    pub fn has(&self, hash: &str, stage: &str, opts: &ApplyOptions) -> bool {
        let Some(file) = self.file(hash, stage, opts) else {
            return false;
        };
        !(opts.no_dxr && (!file.views.is_empty() || file.heap) && file.miss.is_none())
    }

    /// Whether the loaded folder has a miss form beside `hash` of `stage`.
    pub fn has_miss_form(&self, hash: &str, stage: &str) -> bool {
        let Some((key, _)) = stage_key(hash, stage) else {
            return false;
        };
        self.files.get(&key).is_some_and(|file| file.miss.is_some())
    }

    /// Number of loaded files that have a miss form.
    pub fn miss_form_count(&self) -> usize {
        self.files.values().filter(|file| file.miss.is_some()).count()
    }

    /// Whether the replacement in use for `hash` picks structures from the
    /// view heap (its `.views` file's `heap` line).
    pub fn heap_structures(&self, hash: &str) -> bool {
        ReplacementHash::parse(hash).is_some_and(|hash| {
            self.heap.lock().unwrap_or_else(|e| e.into_inner()).contains(&hash)
        })
    }

    /// A deterministic digest of every active shader replacement (bytes,
    /// `.views`, `.miss`, `.interface` and promotion sidecars).
    pub fn identity(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        let mut selected: Vec<ReplacementKey> = self
            .files
            .keys()
            .copied()
            .filter(|&key| self.active(key).is_some())
            .collect();
        selected.sort_unstable_by_key(|key| (key.0.0, key.1));
        hash.update(&(selected.len() as u64).to_le_bytes());
        for key in selected {
            let Some(file) = self.files.get(&key) else { continue };
            hash.update(&key.0.0.to_le_bytes());
            hash.update(&(key.1.len() as u64).to_le_bytes());
            hash.update(key.1.as_bytes());
            hash.update(&(file.bytes.len() as u64).to_le_bytes());
            hash.update(&file.bytes);
            hash.update(&[u8::from(file.heap)]);
            hash.update(&(file.views.len() as u64).to_le_bytes());
            for v in &file.views {
                hash.update(&v.slot.to_le_bytes());
                hash.update(&v.dword.to_le_bytes());
                hash.update(&[u8::from(v.positions)]);
            }
            if let Some(m) = &file.miss {
                hash.update(b"miss");
                hash.update(&(m.bytes.len() as u64).to_le_bytes());
                hash.update(&m.bytes);
            }
            hash.update(&(file.cbvs.len() as u64).to_le_bytes());
            for &(b_reg, slot, entry) in &file.cbvs {
                hash.update(&[b_reg, slot]);
                hash.update(&entry.to_le_bytes());
            }
            hash.update(&(file.srvs.len() as u64).to_le_bytes());
            for &(t_reg, slot, entry, max_bytes) in &file.srvs {
                hash.update(&[t_reg, slot]);
                hash.update(&entry.to_le_bytes());
                hash.update(&max_bytes.to_le_bytes());
            }
            hash.update(&[u8::from(file.srv_shift_dword.is_some())]);
            hash.update(&file.srv_shift_dword.unwrap_or(0).to_le_bytes());
            hash.update(&(file.tsrvs.len() as u64).to_le_bytes());
            for &(t_reg, slot, entry, shape) in &file.tsrvs {
                hash.update(&[t_reg, slot, shape]);
                hash.update(&entry.to_le_bytes());
            }
            hash.update(&[u8::from(file.tsrv_shift_dword.is_some())]);
            hash.update(&file.tsrv_shift_dword.unwrap_or(0).to_le_bytes());
            hash.update(&(file.tuavs.len() as u64).to_le_bytes());
            for &(u_reg, slot, entry, shape) in &file.tuavs {
                hash.update(&[u_reg, slot, shape]);
                hash.update(&entry.to_le_bytes());
            }
            match &file.interface {
                Some(iface) => {
                    hash.update(&[1]);
                    hash.update(&[u8::from(iface.group_base.is_some())]);
                    hash.update(&iface.group_base.unwrap_or(0).to_le_bytes());
                    hash.update(&[u8::from(iface.strides)]);
                    hash.update(&(iface.samplers.len() as u64).to_le_bytes());
                    for (words, cmp) in &iface.samplers {
                        for w in words {
                            hash.update(&w.to_le_bytes());
                        }
                        hash.update(&[u8::from(*cmp)]);
                    }
                }
                None => {
                    hash.update(&[0]);
                }
            }
        }
        *hash.finalize().as_bytes()
    }

    /// Puts the replacement for program `hash` of `stage`, if usable under
    /// `opts`, in place of `host`'s code and adds the structure views it
    /// declares. On refusal `host` is left untouched.
    pub fn apply(
        &self,
        hash: &str,
        stage: &str,
        host: &mut HostShader,
        opts: &ApplyOptions,
    ) -> ApplyOutcome {
        let Some(file) = self.file(hash, stage, opts) else {
            return ApplyOutcome::NotPresent;
        };
        // No-DXR (`no_dxr`, formerly LARP_RT_MISS=1): a replacement that
        // traces structures would be refused by the host and its dispatches
        // dropped. Its miss form, when the folder has one, is taken in its
        // place (every trace a miss, no structure bound); otherwise the
        // translation is left in use.
        let mut miss = None;
        if opts.no_dxr && (!file.views.is_empty() || file.heap) {
            let Some(m) = &file.miss else {
                self.refused.fetch_add(1, Relaxed);
                return ApplyOutcome::Refused("needs miss form".to_owned());
            };
            miss = Some(m);
        }
        let (path, bytes, _digest_set, bindings, views, heap): (&Path, &Vec<u8>, bool, &Vec<Binding>, &[View], bool) =
            match miss {
                Some(m) => (m.path.as_path(), &m.bytes, m.digest_set, &m.bindings, &[], false),
                None => (file.path.as_path(), &file.bytes, file.digest_set, &file.bindings, &file.views, file.heap),
            };
        if !replacement_allowed_on_host(bytes, larp_shader::emit::host_wave32_supported()) {
            self.refused.fetch_add(1, Relaxed);
            return ApplyOutcome::Refused(WAVE32_UNSUPPORTED_REASON.to_owned());
        }
        let mut with = match with_views(host, views) {
            Ok(with) => with,
            Err(why) => {
                self.refused.fetch_add(1, Relaxed);
                return ApplyOutcome::Refused(why);
            }
        };
        // Hand-written replacements read table CBVs/SRVs through `t252` (`SLOT_TABLES`)
        // and view shifts through `t253` (`SLOT_SHIFTS`), not promoted root CBVs/SRVs or
        // packed shifts. Normalize `with` BEFORE validating replacement bindings so
        // stock `.dxil` replacements are never refused on promoted caches.
        let had_abi_opt = !with.promoted_cbvs.is_empty()
            || !with.promoted_srvs.is_empty()
            || !with.promoted_table_srvs.is_empty()
            || with.packed_shifts;
        if !with.promoted_cbvs.is_empty() {
            with.root_cbvs.retain(|&s| s < larp_shader::emit::PROMOTED_CBV_BASE);
            if !with.root_srvs.contains(&larp_shader::emit::SLOT_TABLES) {
                with.root_srvs.push(larp_shader::emit::SLOT_TABLES);
            }
            with.promoted_cbvs.clear();
        }
        if !with.promoted_srvs.is_empty() || !with.promoted_table_srvs.is_empty() {
            with.root_srvs.retain(|&s| {
                !(s >= larp_shader::emit::PROMOTED_SRV_BASE && s < larp_shader::emit::sites::SLOT_RTAS)
            });
            with.user_data.retain(|u| u.root != RootType::Other(larp_shader::emit::USER_PROMOTED_SRV_SHIFTS));
            if !with.root_srvs.contains(&larp_shader::emit::SLOT_TABLES) {
                with.root_srvs.push(larp_shader::emit::SLOT_TABLES);
            }
            with.promoted_srvs.clear();
            with.promoted_table_srvs.clear();
        }
        with.promoted_bundle = 0;
        with.promoted_samplers.clear();
        with.promoted_table_uavs.clear();
        if had_abi_opt {
            with.packed_shifts = false;
            if with.root_srvs.contains(&larp_shader::emit::SLOT_TABLES)
                && !with.root_srvs.contains(&larp_shader::emit::SLOT_SHIFTS)
            {
                with.root_srvs.push(larp_shader::emit::SLOT_SHIFTS);
            }
        }
        let binds_shifts = bindings.iter().any(|b| {
            b.kind == 4
                && b.space == ROOT_CBV_SPACE
                && (b.lower..=b.upper).contains(&u32::from(larp_shader::emit::SLOT_SHIFTS))
        });
        if !binds_shifts {
            with.root_srvs.retain(|&s| s != larp_shader::emit::SLOT_SHIFTS);
        }
        let binds_tables = bindings.iter().any(|b| {
            b.kind == 4
                && b.space == ROOT_CBV_SPACE
                && (b.lower..=b.upper).contains(&u32::from(larp_shader::emit::SLOT_TABLES))
        });
        if !binds_tables {
            with.root_srvs.retain(|&s| s != larp_shader::emit::SLOT_TABLES);
        }
        for &(b_reg, table_slot, entry) in &file.cbvs {
            if !with.root_cbvs.contains(&b_reg) {
                with.root_cbvs.push(b_reg);
            }
            with.promoted_cbvs.push((b_reg, table_slot, entry));
        }
        let needs_raw_shift = !file.srvs.is_empty() || file.tsrvs.iter().any(|&(_, _, _, sh)| sh == 11);
        if needs_raw_shift {
            let Some(shift_dw) = file.srv_shift_dword.or(file.tsrv_shift_dword) else {
                self.refused.fetch_add(1, Relaxed);
                return ApplyOutcome::Refused("missing .srvs/.tsrvs shift dword".to_owned());
            };
            if with.user_data.iter().any(|u| u.index == shift_dw) {
                self.refused.fetch_add(1, Relaxed);
                return ApplyOutcome::Refused(format!(
                    ".srvs/.tsrvs shift dword {shift_dw} collides with existing user_data"
                ));
            }
            with.user_data.push(UserData {
                index: shift_dw,
                slot: 0,
                root: RootType::Other(larp_shader::emit::USER_PROMOTED_SRV_SHIFTS),
                dword: 0,
            });
        }
        for &(t_reg, table_slot, entry, max_bytes) in &file.srvs {
            if !with.root_srvs.contains(&t_reg) {
                with.root_srvs.push(t_reg);
            }
            with.promoted_srvs.push((t_reg, table_slot, entry, max_bytes));
        }
        for &(t_reg, table_slot, entry, shape) in &file.tsrvs {
            with.promoted_table_srvs.push((t_reg, table_slot, entry, shape));
        }
        with.promoted_table_uavs.extend_from_slice(&file.tuavs);
        let undeclared = bindings.iter().find(|b| {
            let unbounded = b.upper < b.lower || b.upper - b.lower >= 256;
            unbounded || (b.lower..=b.upper).any(|r| !declared(&with, b, r))
        });
        if let Some(b) = undeclared {
            self.refused.fetch_add(1, Relaxed);
            return ApplyOutcome::Refused(format!(
                "it binds {b}, which the host does not declare for this program (it declares: {})",
                interface(&with)
            ));
        }
        *host = with;
        host.dxil = bytes.clone();
        // The replacement's own code says how it reads its views: no place is
        // shown an unsigned twin for it.
        host.half_views.clear();
        host.half_accesses = 0;
        // And it takes every entry of its tables as a view's slot alone: none
        // is named by its bytes' place for it (`larp_shader::emit::BYTES_IN_HEAP`).
        host.slot_views = host
            .user_data
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| (u.slot, larp_shader::emit::EVERY_ENTRY))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        // (nor are the translation's meetings its)
        host.lds_meetings = [0; 2];
        self.replaced.fetch_add(1, Relaxed);
        if miss.is_some() {
            self.missed.fetch_add(1, Relaxed);
        }
        if heap {
            let parsed = ReplacementHash::parse(hash).expect("file validated the replacement hash");
            let mut heap = self.heap.lock().unwrap_or_else(|e| e.into_inner());
            if !heap.contains(&parsed) {
                heap.push(parsed);
            }
        }
        ApplyOutcome::Replaced { path: path.to_path_buf(), miss: miss.is_some() }
    }

    /// Program `hash` of `stage` does not translate: counted when the folder
    /// has a replacement for it without an `.interface` file (so it is not
    /// used).
    pub fn untranslated(&self, hash: &str, stage: &str, opts: &ApplyOptions) {
        let Some(file) = self.file(hash, stage, opts) else {
            return;
        };
        if file.interface.is_some() {
            return;
        }
        self.untranslated_files.fetch_add(1, Relaxed);
    }

    /// For program `hash` of `stage`, which does not translate, the interface
    /// its replacement's `.interface` file asks for, if the folder has both
    /// under `opts`: what [`Self::apply`] then puts the replacement in. Made
    /// from the console layout `native`, as the translation binds the same
    /// parameters:
    /// - user data for each `Constants` and `Table` parameter: dword `d` of the
    ///   parameter at index `user_data + d` (a parameter's ranges share it);
    /// - the table lists `t<SLOT_TABLES>` when a table holds views;
    /// - root descriptors (`Descriptor` parameters) as root views `b`, `t` or
    ///   `u<root parameter> space1` by the kind the used-resource list gives (a
    ///   root UAV gets no bias dword: the replacement reads it from its start);
    /// - what the file adds ([`Interface`]).
    ///
    /// A program with a spilled user-data table is refused (its parameters'
    /// dwords are not where the layout says), as is a layout parameter of
    /// another kind. Under `no_dxr`, a file with views/heap is refused when
    /// its miss form is missing (same gating as `apply`).
    pub fn without_translation(
        &self,
        hash: &str,
        stage: &str,
        native: &NativeProgram,
        opts: &ApplyOptions,
    ) -> Option<HostShader> {
        let file = self.file(hash, stage, opts)?;
        let f = file.interface.as_ref()?;
        if opts.no_dxr && (!file.views.is_empty() || file.heap) && file.miss.is_none() {
            self.refused.fetch_add(1, Relaxed);
            return None;
        }
        let refuse = |this: &Self, _why: String| -> Option<HostShader> {
            this.refused.fetch_add(1, Relaxed);
            None
        };
        if larp_shader::spill::is_spilled(native) {
            return refuse(self, "the program does not translate and has a spilled user-data table".to_owned());
        }
        let mut host = HostShader {
            stage: native.stage,
            dxil: Vec::new(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
        };
        for p in &native.layout {
            match p.root {
                RootType::Constants | RootType::Table => {
                    for dword in 0..p.sgprs.max(1) {
                        let index = u32::from(p.user_data) + dword;
                        if !host.user_data.iter().any(|u| u.index == index) {
                            host.user_data.push(UserData { index, slot: p.slot, root: p.root, dword });
                        }
                    }
                }
                RootType::Descriptor => {
                    let kinds: Vec<ResourceType> =
                        native.used.iter().filter(|u| u.slot == p.slot && u.root == p.root).map(|u| u.kind).collect();
                    let list = match kinds.first() {
                        Some(ResourceType::Cbv) => &mut host.root_cbvs,
                        Some(ResourceType::Srv) => &mut host.root_srvs,
                        Some(ResourceType::Uav) => &mut host.root_uavs,
                        _ => return refuse(self, format!("root descriptor parameter {} is read as {kinds:?}", p.slot)),
                    };
                    if !list.contains(&p.slot) {
                        list.push(p.slot);
                    }
                }
                RootType::ImmediateSampler | RootType::ResourceHeap | RootType::SamplerHeap => {}
                RootType::Other(n) => return refuse(self, format!("a layout parameter of kind {n}")),
            }
        }
        let views_in_tables =
            native.used.iter().any(|u| u.root == RootType::Table && !matches!(u.kind, ResourceType::Sampler));
        if views_in_tables {
            host.root_srvs.push(SLOT_TABLES);
        }
        if f.strides {
            host.root_srvs.push(SLOT_STRIDES);
        }
        // The bytes each raw buffer view of the heap begins early by, as the
        // translation binds them for a program that reads views from tables or
        // the heap.
        if views_in_tables || f.strides {
            host.root_srvs.push(SLOT_SHIFTS);
        }
        if let Some(index) = f.group_base {
            if host.user_data.iter().any(|u| u.index == index) {
                return refuse(self, format!("user-data dword {index} is the layout's and the group base's"));
            }
            host.user_data.push(UserData { index, slot: 0, root: RootType::Other(USER_GROUP_BASE), dword: 0 });
        }
        for &(words, compare) in &f.samplers {
            let mut s = StaticSampler::from_words(words);
            if compare {
                s.filter |= 0x80;
            }
            host.samplers.push(words);
            host.static_samplers.push(s);
        }
        host.user_data.sort_by_key(|u| u.index);
        Some(host)
    }
}

/// Reads the folder. Files that fail validation are not loaded and count as
/// refused; an old pre-v0.9.0 lighting-tile pack fails the whole read (as
/// upstream does), because mixing tile layouts breaks all lighting.
fn read(dir: &Path, bundled: bool) -> Result<Replacements, String> {
    let mut files = HashMap::new();
    let mut refused = 0u64;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("the replacement shaders' folder {} cannot be read: {e}", dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();
    let (declarations, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "views"));
    let (cbv_decls, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "cbvs"));
    let (srv_decls, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "srvs"));
    let (tsrv_decls, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "tsrvs"));
    let (tuav_decls, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "tuavs"));
    let (interfaces, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "interface"));
    let (misses, paths): (Vec<PathBuf>, Vec<PathBuf>) = paths
        .into_iter()
        .partition(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".miss.dxil")));
    let mut legacy = Vec::new();
    for path in paths {
        match load_file(&path, bundled) {
            Ok((key, file)) => {
                if key.1 == "compute" && legacy_tile_dxil(&file.bytes) {
                    legacy.push(format!("{}.compute.dxil", key.0));
                }
                files.insert(key, file);
            }
            Err(_why) => {
                refused += 1;
            }
        }
    }
    if !legacy.is_empty() {
        return Err(format!(
            "Incompatible lighting-tile shaders: pre-v0.9.0 shaders use an 8-bit tile layout. \
             This runtime uses a 9-bit wide-tile layout. Mixing them causes horizontal \
             shadow striping and broken lighting. Restore the runtime and shader-replace/ together \
             from the same complete release. Folder {}. Affected files: {}",
            dir.display(),
            legacy.join(", ")
        ));
    }
    for path in declarations {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".views").ok_or_else(|| {
            "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.views".to_owned()
        });
        let declared = declared.and_then(|(hash, stage, _)| {
            let key = (hash, stage);
            if !files.contains_key(&key) {
                return Err(format!(
                    "a declaration of structure views with no usable {}.{}.dxil beside it",
                    key.0, key.1
                ));
            }
            let views = views(&path);
            match views {
                Ok((views, heap)) => {
                    let file = files.get_mut(&key).expect("checked above");
                    file.views = views;
                    file.heap = heap;
                    Ok(())
                }
                Err(why) => {
                    // The container was written to trace these views: without them it is not used.
                    let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                    Err(format!("{why}; the replacement {name} beside it is not used"))
                }
            }
        });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in cbv_decls {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".cbvs")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.cbvs".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("a .cbvs declaration with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                match read_cbvs(&path) {
                    Ok(cbvs) => {
                        files.get_mut(&key).expect("checked above").cbvs = cbvs;
                        Ok(())
                    }
                    Err(why) => {
                        let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                        Err(format!("{why}; the replacement {name} beside it is not used"))
                    }
                }
            });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in srv_decls {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".srvs")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.srvs".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("a .srvs declaration with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                match read_srvs(&path) {
                    Ok((shift_dword, srvs)) => {
                        let f = files.get_mut(&key).expect("checked above");
                        f.srv_shift_dword = Some(shift_dword);
                        f.srvs = srvs;
                        Ok(())
                    }
                    Err(why) => {
                        let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                        Err(format!("{why}; the replacement {name} beside it is not used"))
                    }
                }
            });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in tsrv_decls {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".tsrvs")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.tsrvs".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("a .tsrvs declaration with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                match read_tsrvs(&path) {
                    Ok((shift_dword, tsrvs)) => {
                        let f = files.get_mut(&key).expect("checked above");
                        f.tsrv_shift_dword = shift_dword;
                        f.tsrvs = tsrvs;
                        Ok(())
                    }
                    Err(why) => {
                        let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                        Err(format!("{why}; the replacement {name} beside it is not used"))
                    }
                }
            });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in tuav_decls {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".tuavs")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.tuavs".to_owned())
            .and_then(|(hash, stage, kind)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("a .tuavs declaration with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                let read = if matches!(kind, ShaderKind::Compute | ShaderKind::Pixel) {
                    read_tuavs(&path)
                } else {
                    Err("table UAVs are for compute and pixel programs".to_owned())
                };
                match read {
                    Ok(tuavs) => {
                        files.get_mut(&key).expect("checked above").tuavs = tuavs;
                        Ok(())
                    }
                    Err(why) => {
                        let name = files.remove(&key).map(|f| f.path.display().to_string()).unwrap_or_default();
                        Err(format!("{why}; the replacement {name} beside it is not used"))
                    }
                }
            });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in interfaces {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".interface")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.interface".to_owned())
            .and_then(|(hash, stage, _)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("an interface with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                let interface = read_interface(&path).inspect_err(|_| {
                    if bundled {
                        files.remove(&key);
                    }
                })?;
                files.get_mut(&key).expect("checked above").interface = Some(interface);
                Ok(())
            });
        if declared.is_err() {
            refused += 1;
        }
    }
    for path in misses {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if retired(name) {
            continue;
        }
        let attached = key(name, ".miss.dxil")
            .ok_or_else(|| "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.miss.dxil".to_owned())
            .and_then(|(hash, stage, kind)| {
                let key = (hash, stage);
                if !files.contains_key(&key) {
                    return Err(format!("a miss form with no usable {}.{}.dxil beside it", key.0, key.1));
                }
                let (bytes, digest_set, bindings) = container(&path, stage, kind, bundled)?;
                if bindings.iter().any(|b| b.structure()) {
                    return Err("a miss form that binds a structure".to_owned());
                }
                files.get_mut(&key).expect("checked above").miss =
                    Some(MissForm { path: path.clone(), bytes, digest_set, bindings });
                Ok(())
            });
        // An invalid or orphaned miss form increments refused but leaves the
        // base `.dxil` usable (pascalvodka behavior).
        if attached.is_err() {
            refused += 1;
        }
    }
    files.retain(|_, file| {
        if file.validate_sidecars(bundled).is_ok() {
            true
        } else {
            refused += 1;
            false
        }
    });
    Ok(Replacements {
        files,
        replaced: AtomicU64::new(0),
        refused: AtomicU64::new(refused),
        untranslated_files: AtomicU64::new(0),
        missed: AtomicU64::new(0),
        heap: std::sync::Mutex::new(Vec::new()),
    })
}

include!("retired_shaders.rs");

/// Whether `name` (`<hash>.<stage>.<extension>`) belongs to a retired replacement.
fn retired(name: &str) -> bool {
    RETIRED.iter().any(|r| name.strip_prefix(r).is_some_and(|rest| rest.starts_with('.')))
}

/// The (hash, stage name, stage) a file of the folder is for, by its name:
/// `<16 lower-case hex digits>.<stage><suffix>`.
fn key(name: &str, suffix: &str) -> Option<(ReplacementHash, &'static str, ShaderKind)> {
    let (hash, stage) = name.strip_suffix(suffix)?.split_once('.')?;
    let hash = ReplacementHash::parse(hash)?;
    STAGES.iter().find(|s| s.0 == stage).map(|s| (hash, s.0, s.1))
}

/// The structure views a `.views` file declares: one per line, `<k> <root
/// parameter> <dword>` (decimal; `#` begins a comment), `k` below
/// `RTAS_VIEWS` and each at most once, the dword a multiple of 8 (a view
/// descriptor is 32 bytes), optionally followed by the word `positions`
/// ([`View`]); and a line `heap` for a replacement that also picks
/// structures from the view heap. Whether it has that line.
fn views(path: &Path) -> Result<(Vec<View>, bool), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    views_of(&text)
}

fn views_of(text: &str) -> Result<(Vec<View>, bool), String> {
    let mut views: Vec<View> = Vec::new();
    let mut heap = false;
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line == "heap" {
            heap = true;
            continue;
        }
        let bad =
            |what: &str| format!("line {}: {what} (a line is `<k> <root parameter> <dword>` [positions])", n + 1);
        let mut words: Vec<&str> = line.split_whitespace().collect();
        let positions = words.len() == 4 && words[3] == "positions";
        if positions {
            words.pop();
        }
        let words: Vec<u32> = words
            .into_iter()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not three decimal numbers"))?;
        let &[k, slot, dword] = words.as_slice() else {
            return Err(bad("not three numbers"));
        };
        if k >= u32::from(RTAS_VIEWS) {
            return Err(bad(&format!("structure view {k}: there are {RTAS_VIEWS} (t{SLOT_RTAS}..)")));
        }
        let slot = u8::try_from(slot).map_err(|_| bad(&format!("root parameter {slot}")))?;
        if dword % 8 != 0 {
            return Err(bad(&format!("dword {dword} is not the start of a descriptor (a multiple of 8)")));
        }
        if views.iter().any(|v| u32::from(v.k) == k) {
            return Err(bad(&format!("structure view {k} declared twice")));
        }
        views.push(View { k: k as u8, slot, dword, positions });
    }
    if views.is_empty() {
        return Err("it declares no structure view".to_owned());
    }
    Ok((views, heap))
}

/// Native root CBVs a `.cbvs` sidecar declares: one per line,
/// `<b_reg> <table_root_slot> <entry_index>` (decimal; `#` begins a comment),
/// `b_reg >= PROMOTED_CBV_BASE` and each at most once.
fn read_cbvs(path: &Path) -> Result<Vec<(u8, u8, u32)>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    cbvs_of(&text)
}

fn cbvs_of(text: &str) -> Result<Vec<(u8, u8, u32)>, String> {
    let mut out: Vec<(u8, u8, u32)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| format!("line {}: {what} (expected `<b_reg> <table_slot> <entry>`)", n + 1);
        let words: Vec<u32> = line
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not three decimal numbers"))?;
        let &[b_reg, slot, entry] = words.as_slice() else {
            return Err(bad("not three numbers"));
        };
        let b_reg = u8::try_from(b_reg)
            .ok()
            .filter(|&r| r >= larp_shader::emit::PROMOTED_CBV_BASE)
            .ok_or_else(|| bad("b_reg out of promoted CBV range"))?;
        let slot = u8::try_from(slot).map_err(|_| bad("root parameter slot out of range"))?;
        if out.iter().any(|&(r, _, _)| r == b_reg) {
            return Err(bad(&format!("root CBV b{b_reg} declared twice")));
        }
        out.push((b_reg, slot, entry));
    }
    if out.is_empty() {
        return Err("it declares no root CBV".to_owned());
    }
    Ok(out)
}

/// Native root SRVs a `.srvs` sidecar declares:
/// - `shift <user_data_dword>` (required once; holds packed 2-bit 4-byte biases);
/// - `<t_reg> <table_root_slot> <entry_index> <max_bytes>` (decimal; `#` begins a comment),
///   `t_reg` in `PROMOTED_SRV_BASE..PROMOTED_SRV_BASE + 16`, `max_bytes` in `16..=65536`.
fn read_srvs(path: &Path) -> Result<(u32, Vec<(u8, u8, u32, u32)>), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    srvs_of(&text)
}

fn srvs_of(text: &str) -> Result<(u32, Vec<(u8, u8, u32, u32)>), String> {
    let mut shift_dword: Option<u32> = None;
    let mut out: Vec<(u8, u8, u32, u32)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| {
            format!("line {}: {what} (expected `shift <dword>` or `<t_reg> <table_slot> <entry> <max_bytes>`)", n + 1)
        };
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let ["shift", dw] = parts.as_slice() {
            let dw: u32 = dw.parse().map_err(|_| bad("shift dword not a decimal number"))?;
            if dw >= 32 {
                return Err(bad("shift dword out of range (< 32)"));
            }
            if shift_dword.replace(dw).is_some() {
                return Err(bad("shift dword declared twice"));
            }
            continue;
        }
        let words: Vec<u32> = parts
            .into_iter()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not four decimal numbers"))?;
        let &[t_reg, slot, entry, max_bytes] = words.as_slice() else {
            return Err(bad("not four numbers"));
        };
        let t_reg = u8::try_from(t_reg)
            .ok()
            .filter(|&r| {
                r >= larp_shader::emit::PROMOTED_SRV_BASE
                    && r < larp_shader::emit::PROMOTED_SRV_BASE + 16
                    && r < larp_shader::emit::sites::SLOT_RTAS
            })
            .ok_or_else(|| bad("t_reg out of promoted SRV range"))?;
        let slot = u8::try_from(slot).map_err(|_| bad("root parameter slot out of range"))?;
        if !(16..=0x1_0000).contains(&max_bytes) {
            return Err(bad("max_bytes out of range (16..=65536)"));
        }
        if out.iter().any(|&(r, _, _, _)| r == t_reg) {
            return Err(bad(&format!("root SRV t{t_reg} declared twice")));
        }
        out.push((t_reg, slot, entry, max_bytes));
    }
    if out.is_empty() {
        return Err("it declares no root SRV".to_owned());
    }
    let Some(shift) = shift_dword else {
        return Err("missing `shift <dword>` line".to_owned());
    };
    Ok((shift, out))
}

/// Tier-3 1-DWORD descriptor-table SRVs a `.tsrvs` sidecar declares (`space2`).
fn read_tsrvs(path: &Path) -> Result<(Option<u32>, Vec<(u8, u8, u32, u8)>), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    tsrvs_of(&text)
}

fn tsrvs_of(text: &str) -> Result<(Option<u32>, Vec<(u8, u8, u32, u8)>), String> {
    let mut shift_dword: Option<u32> = None;
    let mut out: Vec<(u8, u8, u32, u8)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| {
            format!(
                "line {}: {what} (expected `shift <dword>` or `<t_reg> <table_slot> <entry> <shape>`)",
                n + 1
            )
        };
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let ["shift", dw] = parts.as_slice() {
            let dw: u32 = dw.parse().map_err(|_| bad("shift dword not a decimal number"))?;
            if dw >= 32 {
                return Err(bad("shift dword out of range (< 32)"));
            }
            if shift_dword.replace(dw).is_some() {
                return Err(bad("shift dword declared twice"));
            }
            continue;
        }
        let &[t_s, slot_s, entry_s, shape_s] = parts.as_slice() else {
            return Err(bad("expected four tokens"));
        };
        let t_reg: u8 = t_s.parse().map_err(|_| bad("t_reg out of range"))?;
        let slot: u8 = slot_s.parse().map_err(|_| bad("root parameter slot out of range"))?;
        let entry: u32 = entry_s.parse().map_err(|_| bad("entry index out of range"))?;
        let shape: u8 = match shape_s {
            "raw" => 11,
            "buf" => 10,
            "bufu" => 10 | 0x80,
            "tex1d" => 1,
            "tex1du" => 1 | 0x80,
            "tex2d" => 2,
            "tex2du" => 2 | 0x80,
            "tex3d" => 4,
            "tex3du" => 4 | 0x80,
            "texcube" => 5,
            "tex1darray" => 6,
            "tex2darray" => 7,
            "tex2darrayu" => 7 | 0x80,
            _ => return Err(bad("unknown SRV shape")),
        };
        if shape == 11 && t_reg >= 16 {
            return Err(bad("raw table SRV t_reg must be < 16"));
        }
        if out.iter().any(|&(r, _, _, _)| r == t_reg) {
            return Err(bad(&format!("table SRV t{t_reg} space2 declared twice")));
        }
        out.push((t_reg, slot, entry, shape));
    }
    if out.is_empty() {
        return Err("it declares no table SRV".to_owned());
    }
    Ok((shift_dword, out))
}

const MOST_TABLE_UAVS: usize = 16;

/// 1-DWORD descriptor-table texture UAVs a `.tuavs` sidecar declares (`space2`).
fn read_tuavs(path: &Path) -> Result<Vec<(u8, u8, u32, u8)>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    tuavs_of(&text)
}

fn tuavs_of(text: &str) -> Result<Vec<(u8, u8, u32, u8)>, String> {
    let mut out: Vec<(u8, u8, u32, u8)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| format!("line {}: {what} (expected `<u_reg> <table_slot> <entry> <shape>`)", n + 1);
        let parts: Vec<&str> = line.split_whitespace().collect();
        let &[u_s, slot_s, entry_s, shape_s] = parts.as_slice() else {
            return Err(bad("expected four tokens"));
        };
        let u_reg: u8 = u_s.parse().map_err(|_| bad("u_reg out of range"))?;
        let slot: u8 = slot_s.parse().map_err(|_| bad("root parameter slot out of range"))?;
        let entry: u32 = entry_s.parse().map_err(|_| bad("entry index out of range"))?;
        let shape: u8 = match shape_s {
            "tex1d" => 1,
            "tex1du" => 1 | 0x80,
            "tex2d" => 2,
            "tex2du" => 2 | 0x80,
            "tex3d" => 4,
            "tex3du" => 4 | 0x80,
            "tex1darray" => 6,
            "tex2darray" => 7,
            "tex2darrayu" => 7 | 0x80,
            _ => return Err(bad("unknown UAV shape")),
        };
        if out.iter().any(|&(r, _, _, _)| r == u_reg) {
            return Err(bad(&format!("table UAV u{u_reg} space2 declared twice")));
        }
        out.push((u_reg, slot, entry, shape));
    }
    if out.is_empty() {
        return Err("it declares no table UAV".to_owned());
    }
    if out.len() > MOST_TABLE_UAVS {
        return Err(format!("it declares {} table UAVs, more than {MOST_TABLE_UAVS}", out.len()));
    }
    Ok(out)
}

/// What an `.interface` file declares ([`Interface`]).
fn read_interface(path: &Path) -> Result<Interface, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    Interface::parse(&text)
}

/// A file of the folder: its key (hash, stage) and contents, or why it is
/// refused.
fn load_file(path: &Path, bundled: bool) -> Result<(ReplacementKey, File), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let Some((hash, stage, kind)) = key(name, ".dxil") else {
        return Err(
            "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.dxil (or .views, a declaration)".to_owned()
        );
    };
    let (bytes, digest_set, bindings) = container(path, stage, kind, bundled)?;
    let file = File {
        path: path.to_owned(),
        bytes,
        digest_set,
        bindings,
        views: Vec::new(),
        heap: false,
        cbvs: Vec::new(),
        srvs: Vec::new(),
        srv_shift_dword: None,
        tsrvs: Vec::new(),
        tsrv_shift_dword: None,
        tuavs: Vec::new(),
        interface: None,
        miss: None,
    };
    Ok(((hash, stage), file))
}

/// A container of the folder, checked: its bytes (the digest set when the
/// file's was wrong), whether it was set, and the resources it binds.
fn container(path: &Path, stage: &str, kind: ShaderKind, bundled: bool) -> Result<(Vec<u8>, bool, Vec<Binding>), String> {
    let mut bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let c = Container::parse(&bytes).map_err(|e| format!("its container does not parse ({e})"))?;
    if c.size != bytes.len() {
        return Err(format!("{} bytes, its container {}", bytes.len(), c.size));
    }
    let part = c.part(FourCC::DXIL).ok_or("a container without a DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("its DXIL part does not parse: {e}"))?;
    if program.kind != kind {
        return Err(format!("a {:?} program, named {stage}", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err("it has a root signature of its own (RTS0); the host's is made from the translation".to_owned());
    }
    let bindings = bindings(&c)?;
    let digest = larp_shader::emit::container_digest(&bytes);
    let digest_set = bytes[4..20] != digest;
    if digest_set {
        if bundled {
            return Err("invalid DXIL digest; restore shader-replace from the matching release".to_owned());
        }
        bytes[4..20].copy_from_slice(&digest);
    }
    Ok((bytes, digest_set, bindings))
}

/// The resources a container binds by register (`PSV0`: the runtime
/// info's size and the info, the resource count, the record size, the
/// records, each starting type, space, lower and upper register, from
/// version 1 (24-byte records) then the resource kind and flags).
fn bindings(c: &Container) -> Result<Vec<Binding>, String> {
    let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part: its bindings cannot be checked")?.data;
    let word = |at: usize| {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "a PSV0 part cut short".to_owned())
    };
    let info = word(0)? as usize;
    let count = word(4 + info)? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = word(8 + info)? as usize;
    if stride < 16 {
        return Err(format!("PSV0 resource records of {stride} bytes"));
    }
    (0..count)
        .map(|i| {
            let at = 12 + info + i * stride;
            Ok(Binding {
                kind: word(at)?,
                space: word(at + 4)?,
                lower: word(at + 8)?,
                upper: word(at + 12)?,
                resource_kind: if stride >= 24 { Some(word(at + 16)?) } else { None },
            })
        })
        .collect()
}

/// Whether the host's root signature declares register `register` of
/// binding `b`'s kind for a stage translated as `host`
/// (`pipeline::host::HostPipeline::new`): user data as root constants at
/// `b0 space0`, root views at `b/t/u<root parameter> space1` (SRVs and UAVs
/// are raw views or, the layer's own, root descriptors), immediate samplers
/// at `s<n> space0`. A structure binds only at a host structure's slot
/// (`t<SLOT_RTAS + k>`), and nothing else does.
fn declared(host: &HostShader, b: &Binding, register: u32) -> bool {
    let root = |slots: &[u8]| b.space == ROOT_CBV_SPACE && u8::try_from(register).is_ok_and(|r| slots.contains(&r));
    let table = |entries: &[(u8, u8, u32, u8)]| {
        b.space == larp_shader::emit::PROMOTED_TABLE_SRV_SPACE
            && u8::try_from(register).is_ok_and(|r| {
                entries.iter().any(|&(tr, _, _, sh)| tr == r && b.matches_shape(sh))
            })
    };
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0) || root(&host.root_cbvs)
        }
        3 => table(&host.promoted_table_srvs),
        4 => {
            (root(&host.root_srvs) && u8::try_from(register).is_ok_and(is_rtas_slot) == b.structure())
                || table(&host.promoted_table_srvs)
        }
        // A typed UAV: a promoted table UAV (`.tuavs`), at its register.
        6 => table(&host.promoted_table_uavs),
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

/// What the host declares for a stage translated as `host`, for returned
/// refusal reasons.
fn interface(host: &HostShader) -> String {
    let slots = |s: &[u8]| s.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let user = host
        .user_data
        .iter()
        .map(|u| format!("{}:{}/{:?}/{}", u.index, u.slot, u.root, u.dword))
        .collect::<Vec<_>>()
        .join(" ");
    let (structures, raw): (Vec<u8>, Vec<u8>) = host.root_srvs.iter().partition(|&&s| is_rtas_slot(s));
    format!(
        "user data b0 space0 {} dwords [dword:root parameter/type/dword {user}]; root CBVs b space1 [{}]; raw SRVs t \
         space1 [{}]; structures t space1 [{}]; raw UAVs u space1 [{}]; immediate samplers s0..s{} space0",
        host.user_data_dwords(),
        slots(&host.root_cbvs),
        slots(&raw),
        slots(&structures),
        slots(&host.root_uavs),
        host.static_samplers.len() as i64 - 1,
    )
}

/// `host` with the structure views `views` declared as the translation of a
/// substituted walk declares them (`emit::sites`): root SRV `SLOT_RTAS + k`,
/// and a user-data dword of kind `USER_RTAS + k` naming the view's table and
/// dword, at the first dword after the translation's last (so the root
/// constants, `user_data_dwords`, cover it). A view the translation already
/// declares must be declared at the same place; why not otherwise.
fn with_views(host: &HostShader, views: &[View]) -> Result<HostShader, String> {
    let mut with = host.clone();
    for v in views {
        let root = RootType::Other(USER_RTAS + u32::from(v.k));
        if let Some(u) = host.user_data.iter().find(|u| u.root == root) {
            if (u.slot, u.dword) != (v.slot, v.dword) {
                return Err(format!(
                    "it declares structure view {} at root parameter {} dword {}, the translation at root parameter {} \
                     dword {}",
                    v.k, v.slot, v.dword, u.slot, u.dword
                ));
            }
        } else {
            let index = with.user_data.iter().map(|u| u.index + 1).max().unwrap_or(0);
            with.user_data.push(UserData { index, slot: v.slot, root, dword: v.dword });
        }
        let slot = SLOT_RTAS + v.k;
        if !with.root_srvs.contains(&slot) {
            with.root_srvs.push(slot);
        }
        if v.positions {
            for slot in [SLOT_INSTANCES + v.k, SLOT_POOL, SLOT_RT_COUNTS] {
                if !with.root_uavs.contains(&slot) {
                    with.root_uavs.push(slot);
                }
            }
        }
    }
    Ok(with)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn test_file(byte: u8) -> File {
        File {
            path: std::env::temp_dir()
                .join(format!("atole-shader-replace-{}", std::process::id()))
                .join("0000000000000001.compute.dxil"),
            bytes: vec![byte],
            digest_set: false,
            bindings: vec![],
            views: vec![],
            heap: false,
            cbvs: Vec::new(),
            srvs: Vec::new(),
            srv_shift_dword: None,
            tsrvs: Vec::new(),
            tsrv_shift_dword: None,
            tuavs: Vec::new(),
            interface: None,
            miss: None,
        }
    }

    fn empty_replacements(files: HashMap<ReplacementKey, File>) -> Replacements {
        Replacements {
            files,
            replaced: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            untranslated_files: AtomicU64::new(0),
            missed: AtomicU64::new(0),
            heap: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn empty_host() -> HostShader {
        HostShader {
            stage: larp_shader::HwStage::Cs,
            dxil: Vec::new(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
        }
    }

    #[test]
    fn builtin_folder_loads_and_gates_guarded_and_no_dxr() {
        let dir = Path::new(env!("ATOLE_BUILTIN_SHADER_REPLACE"));
        let reps = Replacements::load(dir, true).expect("load built-in replacement folder");
        assert!(reps.len() >= 111, "loaded {} files", reps.len());
        assert!(!reps.is_empty());
        assert_eq!(reps.counts().refused, 0, "no bundled file should be refused");

        let guarded_hash = "02737aba304c298a";
        let blocked = ApplyOptions { no_dxr: true, guarded_allowed: false };
        assert!(!reps.has(guarded_hash, "compute", &blocked));
        let allowed = ApplyOptions { no_dxr: false, guarded_allowed: true };
        assert!(reps.has(guarded_hash, "compute", &allowed));

        // An unguarded replacement is present both ways; the five shadow
        // trace programs keep a miss form for no-DXR hosts.
        assert!(reps.has("002e93a6cc2aa355", "compute", &blocked));
        assert!(reps.has("002e93a6cc2aa355", "compute", &allowed));
        for hash in [
            "002e93a6cc2aa355",
            "07c93bfb77fecebb",
            "0e64f14fae060d04",
            "96ccb14ef981fd85",
            "dbdbf36298727135",
        ] {
            assert!(reps.has_miss_form(hash, "compute"), "{hash} needs a miss form");
        }
        assert_eq!(reps.miss_form_count(), 5);

        let mut host = empty_host();
        let outcome = reps.apply(guarded_hash, "compute", &mut host, &blocked);
        assert_eq!(outcome, ApplyOutcome::NotPresent);
        assert!(host.dxil.is_empty());

        // Identity is deterministic for the same folder.
        let again = Replacements::load(dir, true).expect("load again");
        assert_eq!(reps.identity(), again.identity());
    }

    #[test]
    fn replacement_hash_preserves_the_filename_format() {
        let (hash, stage, _) = key("0000caed66eea3b1.compute.dxil", ".dxil").unwrap();
        assert_eq!(hash, ReplacementHash(0x0000_caed_66ee_a3b1));
        assert_eq!(hash.to_string(), "0000caed66eea3b1");
        assert_eq!(stage, "compute");
        for invalid in ["0000CAED66EEA3B1", "0000caed66eea3", "0000caed66eea3bZ"] {
            assert!(ReplacementHash::parse(invalid).is_none());
        }
        assert_eq!(super::stage_name(HwStage::Cs), Some("compute"));
        assert_eq!(super::stage_name(HwStage::Ps), Some("pixel"));
        assert_eq!(super::stage_name(HwStage::Vs), Some("vertex"));
        assert_eq!(super::stage_name(HwStage::Ms), Some("mesh"));
        assert_eq!(super::stage_name(HwStage::Hs), None);
    }

    #[test]
    fn sidecar_parsers_match_real_repository_files() {
        let cbvs = include_str!("../../../shaders/replace/2dc364df5d3278b8.compute.cbvs");
        let srvs = include_str!("../../../shaders/replace/2dc364df5d3278b8.compute.srvs");
        let tsrvs = include_str!("../../../shaders/replace/2dc364df5d3278b8.compute.tsrvs");
        let tuavs = include_str!("../../../shaders/replace/2dc364df5d3278b8.compute.tuavs");
        assert!(!cbvs_of(cbvs).unwrap().is_empty());
        let (shift, roots) = srvs_of(srvs).unwrap();
        assert_eq!(shift, 7);
        assert!(!roots.is_empty());
        let (table_shift, tables) = tsrvs_of(tsrvs).unwrap();
        assert_eq!(table_shift, None);
        assert!(!tables.is_empty());
        assert_eq!(tsrvs_of("shift 4\n0 1 7 raw\n"), Ok((Some(4), vec![(0, 1, 7, 11)])));
        assert!(!tuavs_of(tuavs).unwrap().is_empty());

        // Every bundled promotion sidecar parses.
        let replace_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
        for hash in ["2dc364df5d3278b8", "34fb51b8a0312e82", "940c2635dc1312f4", "f0c91b4d2578f5bf"] {
            let cbvs = read_cbvs(&replace_dir.join(format!("{hash}.compute.cbvs"))).unwrap();
            let (_, srvs) = read_srvs(&replace_dir.join(format!("{hash}.compute.srvs"))).unwrap();
            let (_, tsrvs) = read_tsrvs(&replace_dir.join(format!("{hash}.compute.tsrvs"))).unwrap();
            let tuavs = read_tuavs(&replace_dir.join(format!("{hash}.compute.tuavs"))).unwrap();
            assert!(!cbvs.is_empty() && !srvs.is_empty() && !tsrvs.is_empty() && !tuavs.is_empty());
        }

        // Malformed sidecars are rejected.
        assert!(cbvs_of("").is_err());
        assert!(cbvs_of("1 0 0").is_err());
        assert!(srvs_of("128 0 0 16").is_err());
        assert!(srvs_of("shift 7\n128 0 0 8").is_err());
        assert!(tsrvs_of("").is_err());
        let lines = |n: u32| (0..n).map(|k| format!("{k} 1 {k} tex2d\n")).collect::<String>();
        assert_eq!(tuavs_of(&lines(16)).map(|v| v.len()), Ok(16));
        assert!(tuavs_of(&lines(17)).is_err());
        assert_eq!(
            tuavs_of("0 1 16 tex2d\n1 1 17 tex2du # packed\n").unwrap(),
            vec![(0, 1, 16, 2), (1, 1, 17, 0x82)]
        );
    }

    #[test]
    fn view_interface_and_contract_parsers_work() {
        let (views, heap) = views_of(
            "# comment\n0 1 0\n1 2 8 positions\nheap\n",
        )
        .unwrap();
        assert_eq!(
            views,
            vec![
                View { k: 0, slot: 1, dword: 0, positions: false },
                View { k: 1, slot: 2, dword: 8, positions: true },
            ]
        );
        assert!(heap);
        assert!(views_of("").is_err());
        assert!(views_of("4 1 0").is_err());
        assert!(views_of("0 1 4").is_err());
        assert!(views_of("0 1 0\n0 2 8").is_err());

        let interface = Interface::parse(
            "# comment\nuser 7 group-base\nstrides\nsampler 0 00000000 00c00000 18500000 00000000\n\
             sampler 1 0x1 0x2 0x3 0x4 compare\n",
        )
        .unwrap();
        assert_eq!(interface.group_base, Some(7));
        assert!(interface.strides);
        assert_eq!(interface.samplers.len(), 2);
        assert!(interface.samplers[1].1);
        assert!(Interface::parse("user 7 group-base\nuser 8 group-base\n").is_err());
        assert!(Interface::parse("sampler 1 0 0 0 0\n").is_err());
        assert!(Interface::parse("strides\nstrides extra\n").is_err());

        // Contracts match the bundled source sidecars.
        for &(stem, [cbvs, srvs, tsrvs, tuavs]) in PROMOTIONS {
            let mut file = test_file(1);
            file.path = PathBuf::from(format!("{stem}.dxil"));
            assert!(file.validate_contract().is_err());
            file.cbvs = cbvs_of(cbvs).unwrap();
            let (shift, roots) = srvs_of(srvs).unwrap();
            file.srv_shift_dword = Some(shift);
            file.srvs = roots;
            (file.tsrv_shift_dword, file.tsrvs) = tsrvs_of(tsrvs).unwrap();
            file.tuavs = tuavs_of(tuavs).unwrap();
            assert!(file.validate_contract().is_ok());
            file.tsrvs[0].2 += 1;
            assert!(file.validate_contract().is_err());
            assert!(file.validate_sidecars(false).is_ok());
        }
    }

    #[test]
    fn legacy_tile_dxil_requires_exact_size_and_digest() {
        for &(size, digest) in LEGACY_TILE_DXIL {
            assert!(blake3::Hash::from_hex(digest).is_ok());
            assert!(!legacy_tile_dxil(&vec![0; size]));
        }
        assert!(!legacy_tile_dxil(&[]));
    }

    #[test]
    fn packaged_road_is_refused_without_whole_bias() {
        for &(key, digest) in ROADS {
            let mut bytes = vec![0u8; 32];
            assert!(!packaged_road(key, &bytes[..8]));
            bytes[4..20].copy_from_slice(&digest);
            assert!(packaged_road(key, &bytes));
            assert!(!packaged_road((key.0, "compute"), &bytes));
            let mut file = test_file(0);
            file.path = PathBuf::from("d4f7cbbbf181e452.pixel.dxil");
            file.bytes = bytes;
            let reps = empty_replacements(HashMap::from([(key, file)]));
            assert!(!reps.has("d4f7cbbbf181e452", "pixel", &ApplyOptions::default()));
        }
        assert!(!road_supported(999_999, 606_783, false));
        assert!(road_supported(999_999, 606_783, true));
        assert!(!road_supported(2_097_151, 1_703_935, true));
    }

    #[test]
    fn face_rig_requires_wave64_on_wine_and_the_portable_heap_layout() {
        assert!(face_rig_supported(true, true, 64, 999_999, 606_783));
        for (amd, wine, wave, null, heap_view) in [
            (false, true, 64, 999_999, 606_783),
            (true, false, 64, 999_999, 606_783),
            (true, true, 32, 999_999, 606_783),
            (true, true, 0, 999_999, 606_783),
            (true, true, 64, 0, 1),
            (true, true, 64, 2_097_151, 1_703_935),
            (true, true, 64, 999_999, 606_782),
        ] {
            assert!(!face_rig_supported(amd, wine, wave, null, heap_view));
        }
        let mut file = test_file(1);
        file.path = PathBuf::from("0aa7934094794dbf.compute.dxil");
        let reps = empty_replacements(HashMap::from([(FACE_RIG, file)]));
        assert!(!reps.has("0aa7934094794dbf", "compute", &ApplyOptions::default()));
    }

    #[test]
    fn no_dxr_requires_a_miss_form_and_applies_it_without_views() {
        let key = (ReplacementHash(1), "compute");
        let mut file = test_file(1);
        file.views.push(View { k: 0, slot: 1, dword: 0, positions: false });
        let reps = empty_replacements(HashMap::from([(key, file)]));
        let opts = ApplyOptions { no_dxr: true, guarded_allowed: true };
        let mut host = empty_host();
        assert!(!reps.has("0000000000000001", "compute", &opts));
        assert_eq!(
            reps.apply("0000000000000001", "compute", &mut host, &opts),
            ApplyOutcome::Refused("needs miss form".to_owned())
        );
        assert!(host.dxil.is_empty());
        assert_eq!(reps.counts().refused, 1);
        assert_eq!(reps.counts().replaced, 0);
        assert_eq!(reps.counts().missed, 0);

        // Without no_dxr the full form applies and adds its structure view.
        let full = ApplyOptions { no_dxr: false, guarded_allowed: true };
        let outcome = reps.apply("0000000000000001", "compute", &mut host, &full);
        assert_eq!(
            outcome,
            ApplyOutcome::Replaced { path: test_file(1).path, miss: false }
        );
        assert_eq!(host.dxil, vec![1]);
        assert!(host.root_srvs.contains(&SLOT_RTAS));
        assert_eq!(reps.counts().replaced, 1);

        // With a miss form present: under no_dxr the miss bytes are used and
        // no structure view or heap bit is added.
        let mut with_miss = test_file(1);
        with_miss.views.push(View { k: 0, slot: 1, dword: 0, positions: false });
        with_miss.miss = Some(MissForm {
            path: PathBuf::from("0000000000000001.compute.miss.dxil"),
            bytes: vec![9, 9],
            digest_set: false,
            bindings: vec![],
        });
        let reps = empty_replacements(HashMap::from([(key, with_miss)]));
        assert!(reps.has("0000000000000001", "compute", &opts));
        assert!(reps.has_miss_form("0000000000000001", "compute"));
        assert_eq!(reps.miss_form_count(), 1);
        let mut host = empty_host();
        let outcome = reps.apply("0000000000000001", "compute", &mut host, &opts);
        assert_eq!(
            outcome,
            ApplyOutcome::Replaced {
                path: PathBuf::from("0000000000000001.compute.miss.dxil"),
                miss: true,
            }
        );
        assert_eq!(host.dxil, vec![9, 9]);
        assert!(!host.root_srvs.contains(&SLOT_RTAS));
        assert!(host.user_data.is_empty());
        assert_eq!(reps.counts().replaced, 1);
        assert_eq!(reps.counts().missed, 1);
        assert_eq!(reps.counts().refused, 0);
    }

    #[test]
    fn guarded_shader_policy_and_glass_helper() {
        assert!(is_guarded_shader("02737aba304c298a"));
        assert!(!is_guarded_shader("002e93a6cc2aa355"));
        assert!(is_glass_prepass_hash("cad3ecfdcdcf2a7d"));
        assert!(is_glass_prepass_hash("shaders/replace/cad3ecfdcdcf2a7d.compute.dxil"));
        assert!(is_glass_prepass_hash("CAD3ECFDCDCF2A7D"));
        assert!(!is_glass_prepass_hash("02737aba304c298a"));
    }

    #[test]
    fn without_translation_builds_interface_and_enforces_no_dxr_miss_gate() {
        let hash = "0000000000000002";
        let key = (ReplacementHash(2), "compute");
        let mut file = test_file(0);
        file.path = PathBuf::from(format!("{hash}.compute.dxil"));
        file.interface = Some(Interface {
            group_base: Some(9),
            strides: true,
            samplers: vec![([0, 0, 0, 0], false)],
        });
        let reps = empty_replacements(HashMap::from([(key, file)]));

        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 0,
            layout: vec![larp_shader::RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: Vec::new(),
            io: larp_shader::native::StageIo::default(),
            code: Vec::new(),
        };
        let opts = ApplyOptions { no_dxr: true, guarded_allowed: true };
        let host = reps.without_translation(hash, "compute", &native, &opts).expect("interface built");
        assert_eq!(host.stage, HwStage::Cs);
        assert!(host.dxil.is_empty());
        assert!(host.user_data.iter().any(|u| u.index == 9 && u.root == RootType::Other(USER_GROUP_BASE)));
        assert!(host.root_srvs.contains(&SLOT_STRIDES));
        assert!(host.root_srvs.contains(&SLOT_SHIFTS));
        assert_eq!(host.samplers.len(), 1);
        assert_eq!(host.static_samplers.len(), 1);
        assert_eq!(host.user_data.iter().map(|u| u.index).collect::<Vec<_>>(), vec![0, 1, 2, 3, 9]);

        // Same gating as apply: views+heap under no_dxr requires a miss form.
        let mut file = test_file(0);
        file.path = PathBuf::from(format!("{hash}.compute.dxil"));
        file.interface = Some(Interface::default());
        file.heap = true;
        let reps = empty_replacements(HashMap::from([(key, file)]));
        assert!(reps.without_translation(hash, "compute", &native, &opts).is_none());
        assert_eq!(reps.counts().refused, 1);
    }

    fn synthetic_psv0_wave(min: u32, max: u32) -> Vec<u8> {
        let mut psv = Vec::new();
        psv.extend(48u32.to_le_bytes());
        let mut info = [0u8; 48];
        info[16..20].copy_from_slice(&min.to_le_bytes());
        info[20..24].copy_from_slice(&max.to_le_bytes());
        psv.extend(info);
        psv
    }

    fn synthetic_dxbc_with_psv0(psv: &[u8]) -> Vec<u8> {
        let part_offset = 0x24usize;
        let total = part_offset + 8 + psv.len();
        let mut out = Vec::with_capacity(total);
        out.extend(b"DXBC");
        out.extend([0u8; 16]);
        out.extend(1u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend((total as u32).to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend((part_offset as u32).to_le_bytes());
        out.extend(b"PSV0");
        out.extend((psv.len() as u32).to_le_bytes());
        out.extend(psv);
        out
    }

    #[test]
    fn wave_requirement_reads_psv0_and_refuses_wave32_on_wave64_hosts() {
        let wave32 = synthetic_dxbc_with_psv0(&synthetic_psv0_wave(32, 32));
        let wave64 = synthetic_dxbc_with_psv0(&synthetic_psv0_wave(64, 64));
        let unconstrained = synthetic_dxbc_with_psv0(&synthetic_psv0_wave(0, u32::MAX));
        assert_eq!(
            replacement_wave_requirement(&wave32),
            WaveRequirement::Wave32
        );
        assert_eq!(
            replacement_wave_requirement(&wave64),
            WaveRequirement::Wave64
        );
        assert_eq!(
            replacement_wave_requirement(&unconstrained),
            WaveRequirement::Unspecified
        );
        for malformed in [
            Vec::new(),
            b"DXBC".to_vec(),
            synthetic_dxbc_with_psv0(&[]),
            synthetic_dxbc_with_psv0(&[4, 0, 0, 0]),
            synthetic_dxbc_with_psv0(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]),
        ] {
            assert_eq!(
                replacement_wave_requirement(&malformed),
                WaveRequirement::Unspecified
            );
        }
        assert!(!replacement_allowed_on_host(&wave32, false));
        assert!(replacement_allowed_on_host(&wave32, true));
        assert!(replacement_allowed_on_host(&unconstrained, false));
        assert!(replacement_allowed_on_host(&wave64, false));

        // A wave32-only replacement is refused on a wave64-only host and left
        // untouched so the translator's translation stays in use; a host with
        // wave32 lanes can apply it.
        let key = (ReplacementHash(3), "compute");
        let mut file = test_file(0);
        file.path = PathBuf::from("0000000000000003.compute.dxil");
        file.bytes = wave32.clone();
        let reps = empty_replacements(HashMap::from([(key, file)]));
        let opts = ApplyOptions::default();
        let mut host = empty_host();
        let previous = larp_shader::emit::host_wave32_supported();
        larp_shader::emit::set_host_wave32_supported(false);
        assert_eq!(
            reps.apply("0000000000000003", "compute", &mut host, &opts),
            ApplyOutcome::Refused(WAVE32_UNSUPPORTED_REASON.to_owned())
        );
        assert!(host.dxil.is_empty());
        assert_eq!(reps.counts().refused, 1);
        assert_eq!(reps.counts().replaced, 0);
        larp_shader::emit::set_host_wave32_supported(true);
        assert_eq!(
            reps.apply("0000000000000003", "compute", &mut host, &opts),
            ApplyOutcome::Replaced {
                path: PathBuf::from("0000000000000003.compute.dxil"),
                miss: false,
            }
        );
        assert_eq!(host.dxil, wave32);
        larp_shader::emit::set_host_wave32_supported(previous);
    }

    #[test]
    fn retired_replacements_match_whole_names_only() {
        assert!(retired("adc5c689b0552cc2.mesh.dxil"));
        assert!(retired("b7a81f5b96f4ca93.mesh.views"));
        assert!(retired("6697dff15287e544.compute.dxil"));
        assert!(!retired("6697dff15287e544.pixel.dxil"));
        assert!(!retired("adc5c689b0552cc2.meshx.dxil"));
        assert!(!retired("adc5c689b0552cc2.pixel.dxil"));
    }
}

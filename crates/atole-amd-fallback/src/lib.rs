//! AMD GCN / Vega 8 guardrails:
//! - Guarded shader registry (Adrenalin compiler crash prevention)
//! - Breakable-glass prepass and guarded-replacement routing
//! - Non-DXR / no-ray-tracing policy (indirect-light fallback stand-in)
//! - Far-shadow cascade skipping and root-signature / wave32 helpers
//! - UMA memory watchdog threshold checks
//!
//! This crate intentionally depends only on `std` (`windows-sys` belongs in the
//! host layer). The policy is pure data plus small parsing helpers so it is
//! cheap to evaluate and easy to unit test.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogStatus {
    Normal,
    WarningTrimCaches,
    CriticalAbortAlloc,
}

pub fn evaluate_memory_pressure(used_mb: u64, limit_mb: u64) -> WatchdogStatus {
    if limit_mb == 0 || used_mb >= limit_mb {
        WatchdogStatus::CriticalAbortAlloc
    } else if used_mb * 100 >= limit_mb * 85 {
        WatchdogStatus::WarningTrimCaches
    } else {
        WatchdogStatus::Normal
    }
}

// ---------------------------------------------------------------------------
// Ray-tracing tier constants
// ---------------------------------------------------------------------------

/// `D3D12_RAYTRACING_TIER_NOT_SUPPORTED` (no hardware ray tracing).
pub const NOT_SUPPORTED: u32 = 0;
/// Alias with the full D3D12 constant name.
pub const D3D12_RAYTRACING_TIER_NOT_SUPPORTED: u32 = 0;
/// The minimum tier that exposes inline `RayQuery` / Structure
/// (`D3D12_RAYTRACING_TIER_1_1`). Below this, ray queries cannot be compiled
/// and the no-DXR fallback must route lighting.
pub const D3D12_RAYTRACING_TIER_1_1: u32 = 11;

/// True when a host reporting `tier` cannot run inline ray tracing
/// (`tier < 1.1`: 0 / tier 1.0 report no-DXR; 11 and newer support 1.1+).
pub fn no_dxr_from_tier(tier: u32) -> bool {
    tier < D3D12_RAYTRACING_TIER_1_1
}

// ---------------------------------------------------------------------------
// Guarded shaders (built-in replacements, all compute)
// ---------------------------------------------------------------------------

/// The 13 guarded replacement shader hashes verified in `refs/vodka-rdna`
/// (`apps/larp/build.rs` `GUARDED`).
///
/// Note: the milestone prose mentions "12" guarded shaders (VODKA v0.7.7's
/// twelve ray-query-guarded replacements), but `vodka-rdna` added a 13th
/// (`02737aba304c298a`, `ComputeClosestDepth` from VODKA v0.8.x). The real
/// verified list is 13 entries, all compute shaders.
const GUARDED_SHADER_HASHES: [&str; 13] = [
    "02737aba304c298a",
    "306e8053bb5c7b83",
    "3592426e3e9142d8",
    "36f04a4ed0ad1d9b",
    "3adb6fc86da11a5b",
    "3d121c93c7f9a057",
    "9ac4b1d124bf5473",
    "a1b20bc47e3c9597",
    "a74a0746279f960d",
    "aeb93e0888250bd3",
    "b58eb3ca6ee46427",
    "be59cd593738e557",
    "f22a76fcb967ee59",
];

/// Hash of the breakable-glass alpha prepass shader that AMD's compiler can
/// crash on (`amdxc64`).
pub const GLASS_PREPASS_HASH: &str = "cad3ecfdcdcf2a7d";

/// The 13 built-in guarded replacement hashes (all compute).
pub fn guarded_shader_hashes() -> &'static [&'static str; 13] {
    &GUARDED_SHADER_HASHES
}

/// Case-insensitive hash match that accepts bare hashes as well as names with
/// a prefix or suffix (`0x...`, paths, `hash.compute.dxil`, `CS_<hash>`, ...).
fn hash_token_matches(candidate: &str, expected: &str) -> bool {
    candidate
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|token| token.eq_ignore_ascii_case(expected))
}

/// Whether `hash` is one of the 13 guarded replacement shaders.
///
/// Matching is case-insensitive and accepts the hash with or without a prefix
/// (for example `02737aba304c298a`, `0x02737ABA304C298A`,
/// `shaders/replace/02737aba304c298a.compute.dxil`).
pub fn is_guarded_shader(hash: &str) -> bool {
    guarded_shader_hashes()
        .iter()
        .any(|guarded| hash_token_matches(hash, guarded))
}

// ---------------------------------------------------------------------------
// Shadow cascade skip policy
// ---------------------------------------------------------------------------

/// How many of the sun's shadow cascades (nearest first) keep mesh draws.
///
/// `Off` keeps every cascade; `Keep(n)` leaves out cascades whose cell index is
/// `>= n` (`Keep(2)` keeps the two nearest cascades, `Keep(0)` / `all` skips
/// all of them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShadowSkip {
    #[default]
    Off,
    Keep(u32),
}

/// Parses `ATOLE_SKIP_SHADOW_MESH` / legacy `LARP_SKIP_SHADOW_MESH` following
/// pascalvodka's `far_shadow_keep` parser:
///
/// - `""`, `0`, `off`, `false`, `none` -> [`ShadowSkip::Off`]
/// - `1`, `on`, `true`, `far`, `near`, `smart` -> [`ShadowSkip::Keep(2)`]
/// - `all` -> [`ShadowSkip::Keep(0)`]
/// - `keep=N` / `near=N` (decimal `u32`) -> [`ShadowSkip::Keep(N)`]
///
/// Any other value is an error (the caller logs it and treats it as `Off`).
pub fn parse_shadow_skip(text: &str) -> Result<ShadowSkip, String> {
    let value = text.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "0" | "off" | "false" | "none" => Ok(ShadowSkip::Off),
        "1" | "on" | "true" | "far" | "near" | "smart" => Ok(ShadowSkip::Keep(2)),
        "all" => Ok(ShadowSkip::Keep(0)),
        _ => {
            let number = value
                .strip_prefix("keep=")
                .or_else(|| value.strip_prefix("near="))
                .and_then(|n| n.parse::<u32>().ok());
            match number {
                Some(n) => Ok(ShadowSkip::Keep(n)),
                None => Err(format!(
                    "not a shadow-skip value (off, far, all, keep=N): {text:?}"
                )),
            }
        }
    }
}

/// Lenient parser: returns `Off` and logs a warning to stderr for invalid
/// values, matching upstream's "ignored" behaviour.
pub fn shadow_skip_from_text(text: &str) -> ShadowSkip {
    match parse_shadow_skip(text) {
        Ok(skip) => skip,
        Err(message) => {
            eprintln!("ATOLE_SKIP_SHADOW_MESH: {message}; using off");
            ShadowSkip::Off
        }
    }
}

/// Whether a shadow draw is a *far* cascade that `skip` leaves out.
///
/// Port of pascalvodka's `far_shadow_mesh` using `f64` for the ratio/size
/// comparisons to avoid `f32` overflow or rounding surprises:
///
/// - A depth-only target is a cascade atlas only when it is square in
///   viewport terms and larger than the viewport on at least one axis
///   (`depth < 1.5 * viewport` on *both* axes means it is a plain shadow map
///   the viewport fills, not an atlas).
/// - The atlas is a grid of `cols = round(depth_w / viewport_w)` columns.
/// - The cell is `round(viewport_y / viewport_h) * cols + round(viewport_x / viewport_w)`.
/// - The draw is skipped when `cell >= keep`.
pub fn far_shadow_mesh(
    skip: ShadowSkip,
    depth_w: u32,
    depth_h: u32,
    viewport_x: f32,
    viewport_y: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> bool {
    let keep = match skip {
        ShadowSkip::Off => return false,
        ShadowSkip::Keep(keep) => keep,
    };
    if depth_w == 0 || viewport_w < 1.0 || viewport_w != viewport_h {
        return false;
    }
    let depth_w = depth_w as f64;
    let depth_h = depth_h as f64;
    let vp_w = viewport_w as f64;
    let vp_h = viewport_h as f64;
    if depth_w < 1.5 * vp_w && depth_h < 1.5 * vp_h {
        return false;
    }
    let cols = (depth_w / vp_w).round().max(1.0);
    let col = (viewport_x as f64 / vp_w).round().max(0.0);
    let row = (viewport_y as f64 / vp_h).round().max(0.0);
    let cell = row * cols + col;
    cell >= keep as f64
}

// ---------------------------------------------------------------------------
// AMD host policy
// ---------------------------------------------------------------------------

/// RDNA 3 (Navi 31/32/33) device IDs whose compiler can safely build the
/// breakable-glass prepass (`cad3ecfdcdcf2a7d`). Every other AMD device
/// (including Vega 8 / GCN 5 and RDNA 2 / RDNA 4) leaves it out by default.
const GLASS_SAFE_DEVICE_IDS: [u32; 7] = [
    0x744C, 0x747E, 0x73F0, 0x7480, 0x7483, 0x7499, 0x749F,
];

fn is_glass_safe_device(device_id: u32) -> bool {
    GLASS_SAFE_DEVICE_IDS.contains(&device_id)
}

/// Whether an AMD host should use NaN/Inf-safe (strict) float math.
///
/// Upstream `vodka-rdna` calls this `amd_strict_fp`: strict float math is the
/// default on AMD except the RX 9000 / RDNA 4 allowlist (`0x7550`, `0x7590`),
/// which keeps full fast float math. `ATOLE_AMD_FAST_FP=1` forces fast math
/// off strict mode; `=0` forces strict mode.
fn amd_strict_fp_default(is_amd: bool, device_id: u32) -> bool {
    is_amd && device_id != 0x7550 && device_id != 0x7590
}

/// Resolved AMD / Vega 8 policy for the current host and switches.
///
/// `is_amd` records the adapter vendor so callers such as
/// [`glass_prepass_left_out`] can distinguish "glass prepass left out on an
/// AMD card" from "non-AMD card".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmdPolicy {
    /// Whether this host adapter is AMD (`vendor_id == 0x1002`).
    pub is_amd: bool,
    /// Whether the built-in guarded shader replacements are enabled
    /// (default: AMD hosts).
    pub guarded_shaders: bool,
    /// Whether the breakable-glass prepass (`cad3ecfdcdcf2a7d`) is allowed.
    /// Default false on Vega 8 / GCN 5 and most AMD devices, true on the RDNA 3
    /// allowlist and non-AMD hosts.
    pub glass_prepass: bool,
    /// Host has no hardware ray tracing (`raytracing_tier < 1.1`).
    pub no_dxr: bool,
    /// Whether lighting may run without hardware ray tracing
    /// (default true on AMD / no-DXR hosts).
    pub allow_no_rt: bool,
    /// Whether ray-query reads are routed to a miss (default: `no_dxr`, or
    /// forced on with `ATOLE_RT_MISS=1`).
    pub rt_miss: bool,
    /// Research-only soft-RT walk path (`ATOLE_SOFT_RT`; default false).
    pub soft_rt: bool,
    /// Far-shadow cascade skip mode (default `Keep(2)` on Tier-0 / wave64 AMD).
    pub skip_shadow_mesh: ShadowSkip,
    /// FidelityFX Super Resolution allowed (default forced off).
    pub fsr: bool,
    /// Frame generation allowed (default forced off; no-op in this phase).
    pub frame_generation: bool,
    /// Host wave size is natively wave64 (`wave_lane_min >= 64`, Vega 8 true).
    pub wave64_native: bool,
    /// Use NaN/Inf-safe strict float math (AMD default except RDNA 4
    /// allowlist; `ATOLE_AMD_FAST_FP=1` disables, `=0` forces on).
    pub amd_strict_fp: bool,
}

impl AmdPolicy {
    /// Detects the default policy for a host adapter.
    ///
    /// - AMD vendor: `0x1002`. Vega 8 / GCN 5 example: device `0x15e7`,
    ///   ray-tracing tier 0, wave lanes 64..64.
    /// - `no_dxr = raytracing_tier < 11`.
    /// - `glass_prepass` is true only for non-AMD hosts or the RDNA 3
    ///   allowlist; Vega 8 / GCN 5 defaults to false.
    /// - `rt_miss` defaults to `no_dxr`; `allow_no_rt` to `is_amd || no_dxr`.
    /// - `skip_shadow_mesh` defaults to `Keep(2)` (`far`) on Tier-0 / wave64
    ///   AMD hosts, `Off` otherwise.
    /// - `fsr` / `frame_generation` are forced off by default.
    /// - `wave64_native = wave_lane_min >= 64`.
    /// - `amd_strict_fp` is true on AMD except the RDNA 4 allowlist
    ///   (`0x7550`, `0x7590`).
    pub fn for_host(
        vendor_id: u32,
        device_id: u32,
        raytracing_tier: u32,
        wave_lane_min: u32,
        _wave_lane_max: u32,
    ) -> Self {
        let is_amd = vendor_id == 0x1002;
        let no_dxr = no_dxr_from_tier(raytracing_tier);
        let wave64_native = wave_lane_min >= 64;
        Self {
            is_amd,
            guarded_shaders: is_amd,
            glass_prepass: !is_amd || is_glass_safe_device(device_id),
            no_dxr,
            allow_no_rt: is_amd || no_dxr,
            rt_miss: no_dxr,
            soft_rt: false,
            skip_shadow_mesh: if is_amd && (no_dxr || wave64_native) {
                ShadowSkip::Keep(2)
            } else {
                ShadowSkip::Off
            },
            fsr: false,
            frame_generation: false,
            wave64_native,
            amd_strict_fp: amd_strict_fp_default(is_amd, device_id),
        }
    }

    /// Builds the policy from the host adapter plus `ATOLE_*` environment
    /// switches, falling back to legacy `LARP_*` names when `ATOLE_*` is
    /// absent or empty.
    ///
    /// Switch semantics:
    /// - `ATOLE_GUARDED_SHADERS` / `LARP_GUARDED_SHADERS`: AMD-only, default
    ///   on. Exact trimmed `0` (or `off`/`false`/`no`) turns it off; any other
    ///   value keeps it on (ATOLE additionally treats `off`/`false` as off).
    /// - `ATOLE_AMD_GLASS_PREPASS` / `LARP_AMD_GLASS_PREPASS`: tri-state,
    ///   exact `1` -> true, exact `0` -> false, anything else -> host default.
    /// - `ATOLE_SKIP_SHADOW_MESH` / `LARP_SKIP_SHADOW_MESH`: parsed by
    ///   [`parse_shadow_skip`]; invalid values warn and become `Off`.
    /// - `ATOLE_DXR_FALLBACK` / `LARP_DXR_FALLBACK`: default on; `0`/off/false
    ///   disables `rt_miss` and the no-RT fallback (`allow_no_rt`).
    /// - `ATOLE_RT_MISS` / `LARP_RT_MISS`: exact `1` forces ray-query misses
    ///   on even when the host reports DXR.
    /// - `ATOLE_SOFT_RT` / `LARP_SOFT_RT`: ATOLE requires exact `1`; the legacy
    ///   `LARP_SOFT_RT` keeps its historical "present and not `0`" behaviour.
    /// - `ATOLE_ALLOW_NO_RT` / `LARP_ALLOW_NO_RT`: on/off words override the
    ///   host default (`is_amd || no_dxr`).
    /// - `ATOLE_FSR` / `ATOLE_FRAME_GENERATION`: default off; only `1`/on/true
    ///   permits them (no-op in this phase). Legacy `LARP_FSR` /
    ///   `LARP_FRAME_GENERATION` are consulted as fallbacks.
    /// - `ATOLE_AMD_FAST_FP` / `LARP_AMD_FAST_FP`: exact `1` keeps fast math
    ///   (`amd_strict_fp = false`), exact `0` forces strict safe math
    ///   (`amd_strict_fp = true`); anything else keeps the host default.
    pub fn from_env(
        vendor_id: u32,
        device_id: u32,
        raytracing_tier: u32,
        wave_lane_min: u32,
        wave_lane_max: u32,
    ) -> Self {
        let mut policy = Self::for_host(
            vendor_id,
            device_id,
            raytracing_tier,
            wave_lane_min,
            wave_lane_max,
        );

        if policy.is_amd {
            if let Some(value) = env_value("ATOLE_GUARDED_SHADERS", "LARP_GUARDED_SHADERS") {
                policy.guarded_shaders = !is_off_word(&value);
            }
        }

        if let Some(value) = env_value("ATOLE_AMD_GLASS_PREPASS", "LARP_AMD_GLASS_PREPASS") {
            match value.trim() {
                "1" => policy.glass_prepass = true,
                "0" => policy.glass_prepass = false,
                _ => {}
            }
        }

        if let Some(value) = env_value("ATOLE_SKIP_SHADOW_MESH", "LARP_SKIP_SHADOW_MESH") {
            policy.skip_shadow_mesh = shadow_skip_from_text(&value);
        }

        let dxr_fallback = match env_value("ATOLE_DXR_FALLBACK", "LARP_DXR_FALLBACK") {
            Some(value) => !is_off_word(&value),
            None => true,
        };

        if env_value("ATOLE_RT_MISS", "LARP_RT_MISS")
            .as_deref()
            .map(str::trim)
            == Some("1")
        {
            policy.rt_miss = true;
        }

        policy.soft_rt = soft_rt_from_env();

        if let Some(value) = env_value("ATOLE_ALLOW_NO_RT", "LARP_ALLOW_NO_RT") {
            if let Some(enabled) = parse_tri_bool(&value) {
                policy.allow_no_rt = enabled;
            }
        }

        policy.fsr = env_on_word(env_value("ATOLE_FSR", "LARP_FSR").as_deref());
        policy.frame_generation = env_on_word(
            env_value("ATOLE_FRAME_GENERATION", "LARP_FRAME_GENERATION").as_deref(),
        );

        if let Some(value) = env_value("ATOLE_AMD_FAST_FP", "LARP_AMD_FAST_FP") {
            match value.trim() {
                "1" => policy.amd_strict_fp = false,
                "0" => policy.amd_strict_fp = true,
                _ => {}
            }
        }

        if !dxr_fallback {
            policy.rt_miss = false;
            policy.allow_no_rt = false;
        }

        policy
    }

    /// Alias for the `fsr` field.
    pub fn fsr_enabled(&self) -> bool {
        self.fsr
    }

    /// Alias for the `frame_generation` field.
    pub fn frame_generation_enabled(&self) -> bool {
        self.frame_generation
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var_os(name)
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
}

fn env_value(primary: &str, legacy: &str) -> Option<String> {
    env_nonempty(primary).or_else(|| env_nonempty(legacy))
}

fn normalized(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn is_off_word(value: &str) -> bool {
    matches!(normalized(value).as_str(), "0" | "off" | "false" | "no")
}

fn is_on_word(value: &str) -> bool {
    matches!(normalized(value).as_str(), "1" | "on" | "true" | "yes")
}

fn parse_tri_bool(value: &str) -> Option<bool> {
    if is_on_word(value) {
        Some(true)
    } else if is_off_word(value) {
        Some(false)
    } else {
        None
    }
}

fn env_on_word(value: Option<&str>) -> bool {
    value.is_some_and(is_on_word)
}

fn soft_rt_from_env() -> bool {
    if let Some(value) = env_nonempty("ATOLE_SOFT_RT") {
        // ATOLE semantics: only exact "1" enables soft RT.
        return value.trim() == "1";
    }
    if let Some(value) = env_nonempty("LARP_SOFT_RT") {
        // Legacy pascalvodka semantics: present and not "0".
        return value.trim() != "0";
    }
    false
}

// ---------------------------------------------------------------------------
// Routing helpers
// ---------------------------------------------------------------------------

/// Whether `hash` is the breakable-glass prepass that must be left out.
///
/// True when the hash is `cad3ecfdcdcf2a7d` (case-insensitive, bare or
/// prefixed/suffixed), the host is AMD, and `policy.glass_prepass` is false
/// (Vega 8 / GCN 5 default, or explicit override).
pub fn glass_prepass_left_out(hash: &str, policy: &AmdPolicy) -> bool {
    hash_token_matches(hash, GLASS_PREPASS_HASH) && policy.is_amd && !policy.glass_prepass
}

/// Whether the built-in guarded replacements may actually be used.
///
/// The guarded replacements contain inline `RayQuery` reads guarded by a hit
/// test; on a no-DXR host such as Vega 8 the shader cannot be compiled, so the
/// registry being enabled is not enough: it requires `guarded_shaders` and a
/// host with DXR (`!no_dxr`).
pub fn guarded_replacement_allowed(policy: &AmdPolicy) -> bool {
    policy.guarded_shaders && !policy.no_dxr
}

/// Whether a pipeline retry with `WaveSize(32)` is useful on a host whose
/// reported wave lane range is `min..=max`.
///
/// GCN 5 / Vega 8 is natively wave64 (`min >= 64`): a `WaveSize(32)` retry is
/// rejected by the hardware/driver, so it is never allowed there. RDNA hosts
/// that accept both wave sizes (`min == 32 && max >= 64`) can retry; an
/// unknown range (`0`) is allowed as a conservative default.
pub fn wave32_retry_allowed(min: u32, max: u32) -> bool {
    if min >= 64 {
        false
    } else if min == 0 || max == 0 {
        true
    } else {
        min == 32 && max >= 64
    }
}

/// Number of 32-bit root constant dwords needed to cover root parameter index
/// `max_index` (rounded up to a 4-dword / 16-byte granularity).
///
/// `None` (no root constants) is 0. Examples: `Some(0) -> 4`,
/// `Some(4) -> 8` (dword 4 needs a second 4-dword group), `Some(9) -> 12`,
/// `Some(11) -> 12`.
pub fn root_constant_dwords(max_index: Option<u32>) -> u32 {
    match max_index {
        None => 0,
        Some(index) => {
            let count = index.saturating_add(1);
            let remainder = count % 4;
            if remainder == 0 {
                count
            } else {
                count.saturating_add(4 - remainder)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const ENV_VARS: &[&str] = &[
        "ATOLE_GUARDED_SHADERS",
        "LARP_GUARDED_SHADERS",
        "ATOLE_AMD_GLASS_PREPASS",
        "LARP_AMD_GLASS_PREPASS",
        "ATOLE_SKIP_SHADOW_MESH",
        "LARP_SKIP_SHADOW_MESH",
        "ATOLE_DXR_FALLBACK",
        "LARP_DXR_FALLBACK",
        "ATOLE_RT_MISS",
        "LARP_RT_MISS",
        "ATOLE_SOFT_RT",
        "LARP_SOFT_RT",
        "ATOLE_ALLOW_NO_RT",
        "LARP_ALLOW_NO_RT",
        "ATOLE_FSR",
        "LARP_FSR",
        "ATOLE_FRAME_GENERATION",
        "LARP_FRAME_GENERATION",
        "ATOLE_AMD_FAST_FP",
        "LARP_AMD_FAST_FP",
    ];

    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn new(overrides: &[(&str, &str)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = ENV_VARS
                .iter()
                .map(|&name| (name, std::env::var_os(name)))
                .collect();
            for name in ENV_VARS {
                std::env::remove_var(name);
            }
            for (name, value) in overrides {
                std::env::set_var(name, value);
            }
            Self {
                saved,
                _lock: lock,
            }
        }

        fn set(&self, name: &str, value: &str) {
            std::env::set_var(name, value);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    const AMD_VENDOR: u32 = 0x1002;
    const VEGA8_DEVICE: u32 = 0x15E7;

    fn vega8() -> AmdPolicy {
        AmdPolicy::for_host(AMD_VENDOR, VEGA8_DEVICE, NOT_SUPPORTED, 64, 64)
    }

    #[test]
    fn memory_watchdog_tiers_work() {
        assert_eq!(evaluate_memory_pressure(16_000, 28_672), WatchdogStatus::Normal);
        assert_eq!(
            evaluate_memory_pressure(25_000, 28_672),
            WatchdogStatus::WarningTrimCaches
        );
        assert_eq!(
            evaluate_memory_pressure(29_000, 28_672),
            WatchdogStatus::CriticalAbortAlloc
        );
    }

    #[test]
    fn guarded_shader_registry_has_the_exact_13_hashes() {
        let hashes = guarded_shader_hashes();
        assert_eq!(hashes.len(), 13);
        let expected = [
            "02737aba304c298a",
            "306e8053bb5c7b83",
            "3592426e3e9142d8",
            "36f04a4ed0ad1d9b",
            "3adb6fc86da11a5b",
            "3d121c93c7f9a057",
            "9ac4b1d124bf5473",
            "a1b20bc47e3c9597",
            "a74a0746279f960d",
            "aeb93e0888250bd3",
            "b58eb3ca6ee46427",
            "be59cd593738e557",
            "f22a76fcb967ee59",
        ];
        assert_eq!(hashes, &expected);
        for hash in expected {
            assert!(is_guarded_shader(hash), "{hash} must be guarded");
            assert!(is_guarded_shader(hash.to_uppercase().as_str()));
            assert!(is_guarded_shader(&format!("{hash}.compute.dxil")));
            assert!(is_guarded_shader(&format!("shaders/replace/{hash}.compute.hlsl")));
            assert!(is_guarded_shader(&format!("0x{hash}")));
            assert!(is_guarded_shader(&format!("CS_{hash}")));
        }
        assert!(!is_guarded_shader(GLASS_PREPASS_HASH));
        assert!(!is_guarded_shader("0000000000000000"));
        assert!(!is_guarded_shader(""));
    }

    #[test]
    fn shadow_skip_parser_matches_pascalvodka() {
        for off in ["", "0", "off", "OFF", " false ", "none", "None"] {
            assert_eq!(parse_shadow_skip(off), Ok(ShadowSkip::Off), "{off:?}");
            assert_eq!(shadow_skip_from_text(off), ShadowSkip::Off, "{off:?}");
        }
        for keep2 in ["1", "on", "TRUE", "far", " near ", "smart"] {
            assert_eq!(parse_shadow_skip(keep2), Ok(ShadowSkip::Keep(2)), "{keep2:?}");
        }
        assert_eq!(parse_shadow_skip("all"), Ok(ShadowSkip::Keep(0)));
        assert_eq!(parse_shadow_skip("ALL"), Ok(ShadowSkip::Keep(0)));
        assert_eq!(parse_shadow_skip("keep=4"), Ok(ShadowSkip::Keep(4)));
        assert_eq!(parse_shadow_skip("keep=0"), Ok(ShadowSkip::Keep(0)));
        assert_eq!(parse_shadow_skip(" near=7 "), Ok(ShadowSkip::Keep(7)));
        assert_eq!(parse_shadow_skip("KEEP=12"), Ok(ShadowSkip::Keep(12)));
        assert!(parse_shadow_skip("keep=x").is_err());
        assert!(parse_shadow_skip("keep=-1").is_err());
        assert!(parse_shadow_skip("banana").is_err());
        assert_eq!(shadow_skip_from_text("banana"), ShadowSkip::Off);
    }

    #[test]
    fn vega8_defaults_disable_glass_and_route_no_dxr() {
        let policy = vega8();
        assert!(policy.is_amd);
        assert!(policy.guarded_shaders);
        assert!(!policy.glass_prepass);
        assert!(policy.no_dxr);
        assert!(policy.allow_no_rt);
        assert!(policy.rt_miss);
        assert!(!policy.soft_rt);
        assert_eq!(policy.skip_shadow_mesh, ShadowSkip::Keep(2));
        assert!(!policy.fsr);
        assert!(!policy.frame_generation);
        assert!(!policy.fsr_enabled());
        assert!(!policy.frame_generation_enabled());
        assert!(policy.wave64_native);
        assert!(policy.amd_strict_fp);
    }

    #[test]
    fn rdna3_glass_allowlist_and_rdna4_strict_fp_defaults() {
        for device in [0x744C, 0x747E, 0x73F0, 0x7480, 0x7483, 0x7499, 0x749F] {
            let policy = AmdPolicy::for_host(AMD_VENDOR, device, 11, 32, 64);
            assert!(policy.glass_prepass, "device {device:#x}");
            assert!(!policy.no_dxr);
            assert!(!policy.rt_miss);
            assert!(policy.allow_no_rt);
            assert!(!policy.wave64_native);
            assert!(policy.amd_strict_fp);
        }
        for device in [0x73BF, 0x73DF, 0x743F, 0x7550, 0x7590, VEGA8_DEVICE] {
            let policy = AmdPolicy::for_host(AMD_VENDOR, device, 11, 64, 64);
            assert!(!policy.glass_prepass, "device {device:#x}");
        }
        assert!(!AmdPolicy::for_host(AMD_VENDOR, 0x7550, 11, 64, 64).amd_strict_fp);
        assert!(!AmdPolicy::for_host(AMD_VENDOR, 0x7590, 11, 64, 64).amd_strict_fp);
        assert!(AmdPolicy::for_host(AMD_VENDOR, 0x744C, 11, 64, 64).amd_strict_fp);
    }

    #[test]
    fn nvidia_defaults_keep_glass_and_guarded_off() {
        let policy = AmdPolicy::for_host(0x10DE, 0x1B80, 11, 32, 32);
        assert!(!policy.is_amd);
        assert!(!policy.guarded_shaders);
        assert!(policy.glass_prepass);
        assert!(!policy.no_dxr);
        assert!(!policy.allow_no_rt);
        assert!(!policy.rt_miss);
        assert_eq!(policy.skip_shadow_mesh, ShadowSkip::Off);
        assert!(!policy.wave64_native);
        assert!(!policy.amd_strict_fp);

        let tier0 = AmdPolicy::for_host(0x10DE, 0x1B80, NOT_SUPPORTED, 32, 32);
        assert!(tier0.no_dxr);
        assert!(tier0.allow_no_rt);
        assert!(tier0.rt_miss);
        assert_eq!(tier0.skip_shadow_mesh, ShadowSkip::Off);
    }

    #[test]
    fn no_dxr_tier_boundaries_and_constants() {
        assert_eq!(NOT_SUPPORTED, 0);
        assert_eq!(D3D12_RAYTRACING_TIER_NOT_SUPPORTED, 0);
        assert_eq!(D3D12_RAYTRACING_TIER_1_1, 11);
        assert!(no_dxr_from_tier(NOT_SUPPORTED));
        assert!(no_dxr_from_tier(10));
        assert!(!no_dxr_from_tier(11));
        assert!(!no_dxr_from_tier(12));
        assert!(AmdPolicy::for_host(AMD_VENDOR, VEGA8_DEVICE, 10, 64, 64).no_dxr);
        assert!(!AmdPolicy::for_host(AMD_VENDOR, VEGA8_DEVICE, 11, 64, 64).no_dxr);
    }

    #[test]
    fn glass_prepass_left_out_only_on_amd_without_prepass() {
        let vega = vega8();
        assert!(glass_prepass_left_out(GLASS_PREPASS_HASH, &vega));
        assert!(glass_prepass_left_out("CAD3ECFDCDCF2A7D", &vega));
        assert!(glass_prepass_left_out(
            "shaders/replace/cad3ecfdcdcf2a7d.compute.dxil",
            &vega
        ));
        assert!(!glass_prepass_left_out("02737aba304c298a", &vega));

        let rdna3 = AmdPolicy::for_host(AMD_VENDOR, 0x744C, 11, 32, 64);
        assert!(!glass_prepass_left_out(GLASS_PREPASS_HASH, &rdna3));

        let nvidia = AmdPolicy::for_host(0x10DE, 0x1B80, 11, 32, 32);
        assert!(!glass_prepass_left_out(GLASS_PREPASS_HASH, &nvidia));
    }

    #[test]
    fn guarded_replacements_require_dxr() {
        let vega = vega8();
        assert!(vega.guarded_shaders);
        assert!(vega.no_dxr);
        assert!(!guarded_replacement_allowed(&vega));

        let rdna3 = AmdPolicy::for_host(AMD_VENDOR, 0x744C, 11, 32, 64);
        assert!(guarded_replacement_allowed(&rdna3));

        let mut off = rdna3;
        off.guarded_shaders = false;
        assert!(!guarded_replacement_allowed(&off));
    }

    #[test]
    fn wave32_retry_is_refused_on_wave64_native_hosts() {
        assert!(!wave32_retry_allowed(64, 64));
        assert!(wave32_retry_allowed(0, 0));
        assert!(wave32_retry_allowed(0, u32::MAX));
        assert!(wave32_retry_allowed(32, 64));
        assert!(!wave32_retry_allowed(32, 32));
        assert!(!wave32_retry_allowed(16, 64));
        assert!(!wave32_retry_allowed(64, 0));
    }

    #[test]
    fn root_constant_dwords_round_up_to_four() {
        assert_eq!(root_constant_dwords(None), 0);
        assert_eq!(root_constant_dwords(Some(0)), 4);
        assert_eq!(root_constant_dwords(Some(3)), 4);
        assert_eq!(root_constant_dwords(Some(4)), 8);
        assert_eq!(root_constant_dwords(Some(9)), 12);
        assert_eq!(root_constant_dwords(Some(11)), 12);
        assert_eq!(root_constant_dwords(Some(u32::MAX)), u32::MAX);
    }

    #[test]
    fn far_shadow_mesh_matches_atlas_cells_and_guards() {
        // 4096x4096 atlas = 4x4 cells of 1024x1024, viewport fills one cell.
        let cell = |keep, x, y| {
            far_shadow_mesh(
                ShadowSkip::Keep(keep),
                4096,
                4096,
                x,
                y,
                1024.0,
                1024.0,
            )
        };
        assert!(!cell(2, 0.0, 0.0));
        assert!(!cell(2, 1024.0, 0.0));
        assert!(cell(2, 2048.0, 0.0));
        assert!(cell(2, 1024.0, 1024.0));
        assert!(cell(0, 0.0, 0.0));

        // Off never skips, even far cells.
        assert!(!far_shadow_mesh(
            ShadowSkip::Off,
            4096,
            4096,
            3072.0,
            3072.0,
            1024.0,
            1024.0
        ));
        // A plain 1024x1024 depth target filled by the viewport is not an atlas.
        assert!(!far_shadow_mesh(
            ShadowSkip::Keep(2),
            1024,
            1024,
            0.0,
            0.0,
            1024.0,
            1024.0
        ));
        // Rectangular viewport is rejected.
        assert!(!far_shadow_mesh(
            ShadowSkip::Keep(2),
            4096,
            4096,
            0.0,
            0.0,
            1024.0,
            2048.0
        ));
        // Zero-width depth target is rejected.
        assert!(!far_shadow_mesh(
            ShadowSkip::Keep(2),
            0,
            4096,
            0.0,
            0.0,
            1024.0,
            1024.0
        ));
        // A target larger on only one axis still counts as an atlas (upstream).
        assert!(far_shadow_mesh(
            ShadowSkip::Keep(2),
            4096,
            1024,
            2048.0,
            0.0,
            1024.0,
            1024.0
        ));
    }

    #[test]
    fn from_env_defaults_match_for_host() {
        let _env = EnvGuard::new(&[]);
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, NOT_SUPPORTED, 64, 64),
            vega8()
        );
    }

    #[test]
    fn from_env_guarded_fallback_and_off_words() {
        let env = EnvGuard::new(&[]);
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).rt_miss);

        env.set("ATOLE_GUARDED_SHADERS", "0");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);
        env.set("ATOLE_GUARDED_SHADERS", "off");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);
        env.set("ATOLE_GUARDED_SHADERS", "false");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);
        env.set("ATOLE_GUARDED_SHADERS", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);

        // ATOLE wins over LARP, and empty ATOLE falls back to legacy LARP.
        env.set("ATOLE_GUARDED_SHADERS", "1");
        env.set("LARP_GUARDED_SHADERS", "0");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);
        env.set("ATOLE_GUARDED_SHADERS", "");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).guarded_shaders);
        // Non-AMD hosts keep guarded replacements off.
        assert!(!AmdPolicy::from_env(0x10DE, 0x1B80, 0, 32, 32).guarded_shaders);
    }

    #[test]
    fn from_env_glass_prepass_tri_state_and_legacy() {
        let env = EnvGuard::new(&[]);
        env.set("ATOLE_AMD_GLASS_PREPASS", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).glass_prepass);
        env.set("ATOLE_AMD_GLASS_PREPASS", "0");
        assert!(
            !AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).glass_prepass
        );
        env.set("ATOLE_AMD_GLASS_PREPASS", "yes");
        assert!(AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).glass_prepass);
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).glass_prepass);

        env.set("ATOLE_AMD_GLASS_PREPASS", "");
        env.set("LARP_AMD_GLASS_PREPASS", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).glass_prepass);
        env.set("LARP_AMD_GLASS_PREPASS", "0");
        assert!(
            !AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).glass_prepass
        );
    }

    #[test]
    fn from_env_shadow_skip_parses_and_defaults() {
        let env = EnvGuard::new(&[]);
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Keep(2)
        );

        env.set("ATOLE_SKIP_SHADOW_MESH", "all");
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Keep(0)
        );
        env.set("ATOLE_SKIP_SHADOW_MESH", "keep=1");
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Keep(1)
        );
        env.set("ATOLE_SKIP_SHADOW_MESH", "off");
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Off
        );
        env.set("ATOLE_SKIP_SHADOW_MESH", "banana");
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Off
        );

        env.set("ATOLE_SKIP_SHADOW_MESH", "");
        env.set("LARP_SKIP_SHADOW_MESH", "near=3");
        assert_eq!(
            AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).skip_shadow_mesh,
            ShadowSkip::Keep(3)
        );
    }

    #[test]
    fn from_env_dxr_fallback_rt_miss_soft_rt_and_allow_no_rt() {
        let env = EnvGuard::new(&[]);

        // Defaults on Vega 8.
        let vega = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(vega.rt_miss);
        assert!(vega.allow_no_rt);
        assert!(!vega.soft_rt);

        // DXR_FALLBACK off disables the no-RT route even on Vega 8.
        env.set("ATOLE_DXR_FALLBACK", "0");
        let p = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(!p.rt_miss);
        assert!(!p.allow_no_rt);
        env.set("ATOLE_DXR_FALLBACK", "off");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).rt_miss);
        env.set("ATOLE_DXR_FALLBACK", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).rt_miss);

        // RT_MISS=1 forces misses on a tier-1.1 host; other words do not.
        env.set("ATOLE_RT_MISS", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).rt_miss);
        env.set("ATOLE_RT_MISS", "true");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).rt_miss);

        // Legacy RT_MISS / DXR_FALLBACK fallback.
        env.set("ATOLE_RT_MISS", "");
        env.set("LARP_RT_MISS", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).rt_miss);
        env.set("ATOLE_DXR_FALLBACK", "");
        env.set("LARP_DXR_FALLBACK", "off");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).rt_miss);
        std::env::remove_var("LARP_RT_MISS");
        std::env::remove_var("LARP_DXR_FALLBACK");
        std::env::remove_var("ATOLE_RT_MISS");
        std::env::remove_var("ATOLE_DXR_FALLBACK");

        // SOFT_RT: ATOLE only exact "1"; legacy LARP_SOFT_RT stays non-zero.
        env.set("ATOLE_SOFT_RT", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).soft_rt);
        env.set("ATOLE_SOFT_RT", "true");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).soft_rt);
        env.set("ATOLE_SOFT_RT", "");
        env.set("LARP_SOFT_RT", "true");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).soft_rt);
        env.set("LARP_SOFT_RT", "0");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).soft_rt);
        std::env::remove_var("ATOLE_SOFT_RT");
        std::env::remove_var("LARP_SOFT_RT");

        // ALLOW_NO_RT off word / on word and AMD default.
        env.set("ATOLE_ALLOW_NO_RT", "0");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).allow_no_rt);
        env.set("ATOLE_ALLOW_NO_RT", "");
        env.set("LARP_ALLOW_NO_RT", "1");
        assert!(AmdPolicy::from_env(AMD_VENDOR, 0x744C, 11, 64, 64).allow_no_rt);
        std::env::remove_var("LARP_ALLOW_NO_RT");
        assert!(!AmdPolicy::from_env(0x10DE, 0x1B80, 11, 32, 32).allow_no_rt);
    }

    #[test]
    fn from_env_fsr_frame_generation_and_amd_fast_fp() {
        let env = EnvGuard::new(&[]);
        let p = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(!p.fsr);
        assert!(!p.frame_generation);
        assert!(p.amd_strict_fp);

        env.set("ATOLE_FSR", "1");
        env.set("ATOLE_FRAME_GENERATION", "on");
        let p = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(p.fsr);
        assert!(p.fsr_enabled());
        assert!(p.frame_generation);
        assert!(p.frame_generation_enabled());

        env.set("ATOLE_FSR", "0");
        env.set("ATOLE_FRAME_GENERATION", "true");
        let p = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(!p.fsr);
        assert!(p.frame_generation);

        env.set("ATOLE_FSR", "");
        env.set("LARP_FSR", "1");
        env.set("ATOLE_FRAME_GENERATION", "");
        env.set("LARP_FRAME_GENERATION", "1");
        let p = AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64);
        assert!(p.fsr);
        assert!(p.frame_generation);
        std::env::remove_var("LARP_FSR");
        std::env::remove_var("LARP_FRAME_GENERATION");
        std::env::remove_var("ATOLE_FSR");
        std::env::remove_var("ATOLE_FRAME_GENERATION");

        // AMD_FAST_FP: "1" keeps fast math (strict off), "0" forces strict.
        env.set("ATOLE_AMD_FAST_FP", "1");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).amd_strict_fp);
        env.set("ATOLE_AMD_FAST_FP", "0");
        assert!(AmdPolicy::from_env(AMD_VENDOR, 0x7550, 11, 64, 64).amd_strict_fp);
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).amd_strict_fp);
        env.set("ATOLE_AMD_FAST_FP", "yes");
        assert!(AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).amd_strict_fp);
        env.set("ATOLE_AMD_FAST_FP", "");
        env.set("LARP_AMD_FAST_FP", "1");
        assert!(!AmdPolicy::from_env(AMD_VENDOR, VEGA8_DEVICE, 0, 64, 64).amd_strict_fp);
    }
}

//! Core runtime configuration, Agility SDK selection, native mesh bridge, and
//! the Hito 2 runtime base ported from `refs/vodka` v0.9.2.
//!
//! Ported pieces keep the upstream producer -> consumer contracts while
//! replacing external crates with small, auditable code that only uses `std`
//! and `windows-sys` (already pinned by `atole-mh`). Hito 3 adds the host
//! D3D12 device layer (`d3d12_host`): device creation, vtable PSO hooks,
//! GFX10 -> DXIL translation, shader replacements and root signatures.

use atole_amd_fallback::{AmdPolicy, ShadowSkip};

pub mod agility;
mod api_stats;
pub mod bcpack;
pub mod boot;
pub mod config;
pub mod d3d12_host;
pub mod dxil_validation;
pub mod frame_clock;
pub mod gpu;
pub mod hle;
pub mod loader;
pub mod logging;
pub mod console_fence;
pub mod console_heap;
pub mod console_list;
pub mod console_queue;
pub mod memory;
pub mod mh_bridge;
pub mod mesh;
pub mod pe;
pub mod policy;
pub mod pager_trace;
pub mod presenter;
pub mod resolution;
pub mod shader_cache;
pub mod switch;
pub mod title_probe;
pub mod warm_cache;

/// Serializes tests that mutate process-global mesh environment variables or
/// initialize the `mh-emu` global paths.
#[cfg(test)]
pub(crate) static TEST_MESH_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub capture_enabled: bool,
    pub skip_shadow_mesh_far: bool,
    pub enable_amd_guarded_shaders: bool,
    pub enable_dxr_fallback: bool,
    pub memory_watchdog_limit_mb: u64,
    /// Typed far-shadow cascade skip policy (`ATOLE_SKIP_SHADOW_MESH`).
    pub skip_shadow_mesh: ShadowSkip,
    /// Whether the AMD breakable-glass prepass is allowed
    /// (`ATOLE_AMD_GLASS_PREPASS`, tri-state, default off).
    pub amd_glass_prepass: bool,
    /// FidelityFX Super Resolution allowed (`ATOLE_FSR`, default off).
    pub fsr: bool,
    /// Frame generation allowed (`ATOLE_FRAME_GENERATION`, default off).
    pub frame_generation: bool,
    /// Typed mesh-hybrid v0.10.16 tuning (`TOPO_CACHE=auto`,
    /// `BARRIER_FUSION=on`, `MAX_INFLIGHT=12`, `SCRATCH_MB=96`, `CAPTURE=0`).
    pub mesh_tuning: atole_mh::tuning::MeshTuning,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            capture_enabled: false,
            skip_shadow_mesh_far: true,
            enable_amd_guarded_shaders: true,
            enable_dxr_fallback: true,
            // Default safety threshold for 32 GB UMA laptops
            memory_watchdog_limit_mb: 28_672,
            // Far shadow cascades skipped on Tier-0 / wave64 AMD hosts.
            skip_shadow_mesh: ShadowSkip::Keep(2),
            amd_glass_prepass: false,
            fsr: false,
            frame_generation: false,
            mesh_tuning: atole_mh::tuning::MeshTuning::default(),
        }
    }
}

/// Builds the AMD/Vega 8 policy for a probed host adapter, applying the
/// `ATOLE_*` / legacy `LARP_*` environment switches.
pub fn amd_policy_for(probe: &gpu::HostGpuProbe) -> AmdPolicy {
    AmdPolicy::from_env(
        probe.adapter.vendor_id,
        probe.adapter.device_id,
        probe.raytracing_tier,
        probe.wave_lane_count_min,
        probe.wave_lane_count_max,
    )
}

/// Stable label for a [`ShadowSkip`] policy (`off`, `far`, `all`, `keep=N`).
pub fn shadow_skip_label(skip: ShadowSkip) -> String {
    match skip {
        ShadowSkip::Off => "off".to_owned(),
        ShadowSkip::Keep(0) => "all".to_owned(),
        ShadowSkip::Keep(2) => "far".to_owned(),
        ShadowSkip::Keep(n) => format!("keep={n}"),
    }
}

/// Sanitized one-line host GPU capability summary (no paths).
pub fn gpu_caps_summary(probe: &gpu::HostGpuProbe) -> String {
    format!(
        "wave_lanes={}..{} wave64_required={} highest_shader_model=0x{:x} supports_sm66={} resource_binding_tier={} driver_fingerprint=0x{:016x}",
        probe.wave_lane_count_min,
        probe.wave_lane_count_max,
        probe.wave64_required,
        probe.highest_shader_model,
        probe.supports_sm66,
        probe.resource_binding_tier,
        probe.adapter.driver_fingerprint
    )
}

/// Sanitized one-line AMD policy summary (no paths).
pub fn amd_policy_summary(policy: &AmdPolicy) -> String {
    format!(
        "no_dxr={} allow_no_rt={} guarded_shaders={} guarded_replacements={} glass_prepass={} skip_shadow_mesh={} rt_miss={} soft_rt={} fsr={} frame_generation={} wave64_native={}",
        policy.no_dxr,
        policy.allow_no_rt,
        policy.guarded_shaders,
        atole_amd_fallback::guarded_replacement_allowed(policy),
        policy.glass_prepass,
        shadow_skip_label(policy.skip_shadow_mesh),
        policy.rt_miss,
        policy.soft_rt,
        policy.fsr_enabled(),
        policy.frame_generation_enabled(),
        policy.wave64_native
    )
}

fn lookup_value<F>(lookup: &mut F, primary: &str, legacy: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    lookup(primary)
        .filter(|value| !value.is_empty())
        .or_else(|| lookup(legacy).filter(|value| !value.is_empty()))
}

fn normalized_switch(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn is_off_word(value: &str) -> bool {
    matches!(normalized_switch(value).as_str(), "0" | "off" | "false" | "no")
}

fn is_on_word(value: &str) -> bool {
    matches!(normalized_switch(value).as_str(), "1" | "on" | "true" | "yes")
}

impl RuntimeConfig {
    /// Alias for [`amd_policy_for`] for callers that already hold a
    /// [`RuntimeConfig`].
    pub fn amd_policy_for(probe: &gpu::HostGpuProbe) -> AmdPolicy {
        amd_policy_for(probe)
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|key| {
            std::env::var_os(key).map(|value| value.to_string_lossy().into_owned())
        })
    }

    /// Pure switch parser used by [`Self::from_env`] and unit tests.
    ///
    /// The lookup closure receives a single variable name (primary `ATOLE_*`
    /// or legacy `LARP_*`); empty values are treated as unset so the legacy
    /// fallback matches [`switch::env_var`] / `AmdPolicy::from_env`.
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut cfg = Self::default();
        if let Some(value) = lookup_value(&mut lookup, "ATOLE_CAPTURE", "LARP_CAPTURE") {
            cfg.capture_enabled =
                switch::value_on("ATOLE_CAPTURE", Some(std::ffi::OsStr::new(value.as_str())));
        }
        if let Some(value) = lookup_value(
            &mut lookup,
            "ATOLE_SKIP_SHADOW_MESH",
            "LARP_SKIP_SHADOW_MESH",
        ) {
            cfg.skip_shadow_mesh = atole_amd_fallback::shadow_skip_from_text(&value);
            cfg.skip_shadow_mesh_far = matches!(cfg.skip_shadow_mesh, ShadowSkip::Keep(_));
        }
        if let Some(value) = lookup_value(
            &mut lookup,
            "ATOLE_GUARDED_SHADERS",
            "LARP_GUARDED_SHADERS",
        ) {
            cfg.enable_amd_guarded_shaders = !is_off_word(&value);
        }
        if let Some(value) = lookup_value(
            &mut lookup,
            "ATOLE_AMD_GLASS_PREPASS",
            "LARP_AMD_GLASS_PREPASS",
        ) {
            match value.trim() {
                "1" => cfg.amd_glass_prepass = true,
                "0" => cfg.amd_glass_prepass = false,
                _ => {}
            }
        }
        if let Some(value) = lookup_value(
            &mut lookup,
            "ATOLE_DXR_FALLBACK",
            "LARP_DXR_FALLBACK",
        ) {
            cfg.enable_dxr_fallback = !is_off_word(&value);
        }
        if let Some(value) = lookup_value(&mut lookup, "ATOLE_FSR", "LARP_FSR") {
            cfg.fsr = is_on_word(&value);
        }
        if let Some(value) = lookup_value(
            &mut lookup,
            "ATOLE_FRAME_GENERATION",
            "LARP_FRAME_GENERATION",
        ) {
            cfg.frame_generation = is_on_word(&value);
        }
        cfg.mesh_tuning = atole_mh::tuning::MeshTuning::from_lookup(&mut lookup);
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    #[test]
    fn default_config_is_safe_for_vega8_uma() {
        let cfg = RuntimeConfig::default();
        assert!(!cfg.capture_enabled, "scored runs must default to capture-off");
        assert!(cfg.skip_shadow_mesh_far);
        assert!(cfg.enable_amd_guarded_shaders);
        assert!(cfg.enable_dxr_fallback);
        assert_eq!(cfg.memory_watchdog_limit_mb, 28_672);
        assert_eq!(cfg.skip_shadow_mesh, ShadowSkip::Keep(2));
        assert!(!cfg.amd_glass_prepass);
        assert!(!cfg.fsr);
        assert!(!cfg.frame_generation);
        assert_eq!(cfg.mesh_tuning, atole_mh::tuning::MeshTuning::default());
        assert_eq!(cfg.mesh_tuning.topo_cache, atole_mh::tuning::TopoCacheMode::Auto);
        assert!(cfg.mesh_tuning.barrier_fusion);
        assert_eq!(cfg.mesh_tuning.max_inflight, 12);
        assert_eq!(cfg.mesh_tuning.scratch_mb, 96);
        assert!(!cfg.mesh_tuning.capture);
    }

    #[test]
    fn from_lookup_parses_typed_mesh_tuning() {
        let cfg = cfg_from(&[
            ("MESH_HYBRID_TOPO_CACHE", "off"),
            ("MESH_HYBRID_BARRIER_FUSION", "0"),
            ("MESH_HYBRID_MAX_INFLIGHT", "8"),
            ("ATOLE_MH_SCRATCH_MB", "112"),
            ("MESH_HYBRID_CAPTURE", "1"),
        ]);
        assert_eq!(cfg.mesh_tuning.topo_cache, atole_mh::tuning::TopoCacheMode::Off);
        assert!(!cfg.mesh_tuning.barrier_fusion);
        assert_eq!(cfg.mesh_tuning.max_inflight, 8);
        assert_eq!(cfg.mesh_tuning.scratch_mb, 112);
        assert!(cfg.mesh_tuning.capture);
    }

    fn cfg_from(pairs: &[(&str, &str)]) -> RuntimeConfig {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        RuntimeConfig::from_lookup(|key| map.get(key).map(|value| (*value).to_owned()))
    }

    #[test]
    fn from_lookup_defaults_match_default_config() {
        assert_eq!(cfg_from(&[]), RuntimeConfig::default());
    }

    #[test]
    fn from_lookup_shadow_skip_is_typed_and_keeps_legacy_fallback() {
        let all = cfg_from(&[("ATOLE_SKIP_SHADOW_MESH", "all")]);
        assert_eq!(all.skip_shadow_mesh, ShadowSkip::Keep(0));
        assert!(all.skip_shadow_mesh_far, "all (Keep(0)) is still active");

        let off = cfg_from(&[("ATOLE_SKIP_SHADOW_MESH", "off")]);
        assert_eq!(off.skip_shadow_mesh, ShadowSkip::Off);
        assert!(!off.skip_shadow_mesh_far);

        let keep1 = cfg_from(&[("ATOLE_SKIP_SHADOW_MESH", "keep=1")]);
        assert_eq!(keep1.skip_shadow_mesh, ShadowSkip::Keep(1));
        assert!(keep1.skip_shadow_mesh_far);

        let legacy = cfg_from(&[
            ("ATOLE_SKIP_SHADOW_MESH", ""),
            ("LARP_SKIP_SHADOW_MESH", "keep=3"),
        ]);
        assert_eq!(legacy.skip_shadow_mesh, ShadowSkip::Keep(3));
        assert!(legacy.skip_shadow_mesh_far);

        let legacy_off = cfg_from(&[("LARP_SKIP_SHADOW_MESH", "0")]);
        assert_eq!(legacy_off.skip_shadow_mesh, ShadowSkip::Off);
        assert!(!legacy_off.skip_shadow_mesh_far);
    }

    #[test]
    fn from_lookup_parses_glass_guarded_dxr_fsr_and_frame_generation() {
        let changed = cfg_from(&[
            ("ATOLE_GUARDED_SHADERS", "0"),
            ("ATOLE_AMD_GLASS_PREPASS", "1"),
            ("ATOLE_DXR_FALLBACK", "off"),
            ("ATOLE_FSR", "1"),
            ("ATOLE_FRAME_GENERATION", "on"),
        ]);
        assert!(!changed.enable_amd_guarded_shaders);
        assert!(changed.amd_glass_prepass);
        assert!(!changed.enable_dxr_fallback);
        assert!(changed.fsr);
        assert!(changed.frame_generation);

        let tri_unknown = cfg_from(&[("ATOLE_AMD_GLASS_PREPASS", "yes")]);
        assert!(
            !tri_unknown.amd_glass_prepass,
            "unknown tri-state keeps the default off"
        );

        let legacy = cfg_from(&[
            ("ATOLE_GUARDED_SHADERS", ""),
            ("LARP_GUARDED_SHADERS", "off"),
            ("ATOLE_AMD_GLASS_PREPASS", ""),
            ("LARP_AMD_GLASS_PREPASS", "1"),
            ("ATOLE_DXR_FALLBACK", ""),
            ("LARP_DXR_FALLBACK", "0"),
            ("ATOLE_FSR", ""),
            ("LARP_FSR", "true"),
            ("ATOLE_FRAME_GENERATION", ""),
            ("LARP_FRAME_GENERATION", "1"),
        ]);
        assert!(!legacy.enable_amd_guarded_shaders);
        assert!(legacy.amd_glass_prepass);
        assert!(!legacy.enable_dxr_fallback);
        assert!(legacy.fsr);
        assert!(legacy.frame_generation);
    }

    static POLICY_ENV_LOCK: Mutex<()> = Mutex::new(());
    const POLICY_ENV_VARS: &[&str] = &[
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

    struct PolicyEnvGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
        _lock: MutexGuard<'static, ()>,
    }

    impl PolicyEnvGuard {
        fn new(overrides: &[(&str, &str)]) -> Self {
            let lock = POLICY_ENV_LOCK
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let saved = POLICY_ENV_VARS
                .iter()
                .map(|&name| (name, std::env::var_os(name)))
                .collect();
            for name in POLICY_ENV_VARS {
                std::env::remove_var(name);
            }
            for (name, value) in overrides {
                std::env::set_var(name, value);
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for PolicyEnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    fn vega8_probe() -> gpu::HostGpuProbe {
        gpu::HostGpuProbe {
            adapter: gpu::HostAdapterInfo {
                name: "synthetic".to_owned(),
                vendor_id: 0x1002,
                device_id: 0x15e7,
                adapter_index: 0,
                adapter_luid: 0,
                dedicated_vram_mb: 0,
                shared_system_memory_mb: 0,
                video_memory: None,
                driver_fingerprint: 0,
            },
            feature_level: 0xc100,
            mesh_shader_tier: 0,
            raytracing_tier: 0,
            resource_binding_tier: 3,
            wave_lane_count_min: 64,
            wave_lane_count_max: 64,
            wave64_required: true,
            highest_shader_model: 0x65,
            supports_sm66: false,
            device_created: true,
        }
    }

    #[test]
    fn amd_policy_for_vega8_defaults_route_no_dxr_and_disable_glass() {
        let probe = vega8_probe();
        let _env = PolicyEnvGuard::new(&[]);
        let policy = RuntimeConfig::amd_policy_for(&probe);
        assert_eq!(policy, amd_policy_for(&probe));
        assert!(policy.is_amd);
        assert!(policy.no_dxr);
        assert!(policy.allow_no_rt);
        assert!(policy.rt_miss);
        assert!(policy.guarded_shaders);
        assert!(!atole_amd_fallback::guarded_replacement_allowed(&policy));
        assert!(!policy.glass_prepass);
        assert_eq!(policy.skip_shadow_mesh, ShadowSkip::Keep(2));
        assert!(!policy.fsr);
        assert!(!policy.fsr_enabled());
        assert!(!policy.frame_generation);
        assert!(!policy.frame_generation_enabled());
        assert!(policy.wave64_native);
    }

    #[test]
    fn amd_policy_for_vega8_reads_shadow_skip_switches() {
        let probe = vega8_probe();
        for (value, expected) in [
            ("all", ShadowSkip::Keep(0)),
            ("off", ShadowSkip::Off),
            ("keep=1", ShadowSkip::Keep(1)),
        ] {
            let _env = PolicyEnvGuard::new(&[("ATOLE_SKIP_SHADOW_MESH", value)]);
            let policy = amd_policy_for(&probe);
            assert_eq!(policy.skip_shadow_mesh, expected, "{value}");
        }
        {
            let _env = PolicyEnvGuard::new(&[("LARP_SKIP_SHADOW_MESH", "all")]);
            let policy = amd_policy_for(&probe);
            assert_eq!(policy.skip_shadow_mesh, ShadowSkip::Keep(0));
            assert!(policy.no_dxr);
        }
    }

    #[test]
    fn summary_helpers_are_stable_and_sanitized() {
        assert_eq!(shadow_skip_label(ShadowSkip::Off), "off");
        assert_eq!(shadow_skip_label(ShadowSkip::Keep(0)), "all");
        assert_eq!(shadow_skip_label(ShadowSkip::Keep(2)), "far");
        assert_eq!(shadow_skip_label(ShadowSkip::Keep(3)), "keep=3");

        let probe = vega8_probe();
        let caps = gpu_caps_summary(&probe);
        assert_eq!(
            caps,
            "wave_lanes=64..64 wave64_required=true highest_shader_model=0x65 supports_sm66=false resource_binding_tier=3 driver_fingerprint=0x0000000000000000"
        );

        let policy = AmdPolicy::for_host(0x1002, 0x15e7, 0, 64, 64);
        let text = amd_policy_summary(&policy);
        assert!(text.contains("no_dxr=true"), "{text}");
        assert!(text.contains("allow_no_rt=true"), "{text}");
        assert!(text.contains("guarded_shaders=true"), "{text}");
        assert!(text.contains("guarded_replacements=false"), "{text}");
        assert!(text.contains("glass_prepass=false"), "{text}");
        assert!(text.contains("skip_shadow_mesh=far"), "{text}");
        assert!(text.contains("rt_miss=true"), "{text}");
        assert!(text.contains("soft_rt=false"), "{text}");
        assert!(text.contains("fsr=false"), "{text}");
        assert!(text.contains("frame_generation=false"), "{text}");
        assert!(text.contains("wave64_native=true"), "{text}");
    }
}

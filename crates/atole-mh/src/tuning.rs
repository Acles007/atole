//! Typed runtime tuning for the pinned `mesh-hybrid-rs` engine.
//!
//! The ATOLE defaults are the validated Vega 8 / Tier-0 production values from
//! `mesh-hybrid-rs v0.10.16`:
//! - `TOPO_CACHE=auto`
//! - `BARRIER_FUSION=on`
//! - `MAX_INFLIGHT=12`
//! - `SCRATCH_MB=96` (compact cross-CL scratch pool)
//! - `CAPTURE=0` (zero-cost diagnostics unless explicitly enabled)

use std::ffi::OsStr;

/// Compact scratch pool default validated on Vega 8 (MiB).
pub const DEFAULT_SCRATCH_MB: u32 = 96;
/// Engine lower bound for the compact scratch pool (`MESH_HYBRID_SCRATCH_MB`).
pub const MIN_SCRATCH_MB: u32 = 72;
/// Engine upper bound for the compact scratch pool (`MESH_HYBRID_SCRATCH_MB`).
pub const MAX_SCRATCH_MB: u32 = 512;
/// Default in-flight submission pacing cap (`MESH_HYBRID_MAX_INFLIGHT`).
pub const DEFAULT_MAX_INFLIGHT: u32 = 12;
/// Engine maximum for the in-flight submission pacing cap.
pub const MAX_MAX_INFLIGHT: u32 = 256;
/// Legacy pre-v0.10.12 fixed scratch reservation (32 ring windows), kept only
/// for logging the memory saving of the compact pool.
pub const LEGACY_FIXED_SCRATCH_MIB: u64 = 339;

/// Typed `MESH_HYBRID_TOPO_CACHE` mode (`auto` or `off`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopoCacheMode {
    Auto,
    Off,
}

impl TopoCacheMode {
    pub fn enabled(self) -> bool {
        matches!(self, Self::Auto)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
}

/// Typed mesh-hybrid runtime tuning with production defaults for Vega 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshTuning {
    pub topo_cache: TopoCacheMode,
    pub barrier_fusion: bool,
    pub max_inflight: u32,
    pub scratch_mb: u32,
    pub capture: bool,
}

impl Default for MeshTuning {
    fn default() -> Self {
        Self {
            topo_cache: TopoCacheMode::Auto,
            barrier_fusion: true,
            max_inflight: DEFAULT_MAX_INFLIGHT,
            scratch_mb: DEFAULT_SCRATCH_MB,
            capture: false,
        }
    }
}

fn env_nonempty(lookup: &mut impl FnMut(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key).filter(|v| !v.trim().is_empty())
}

fn is_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    )
}

fn is_on_or_auto(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes" | "auto"
    )
}

impl MeshTuning {
    /// Parses the effective tuning from the process environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Pure environment parser shared with `RuntimeConfig::from_lookup` and
    /// unit tests. `ATOLE_MH_SCRATCH_MB` takes precedence over the engine's
    /// `MESH_HYBRID_SCRATCH_MB`.
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut cfg = Self::default();

        if let Some(raw) = env_nonempty(&mut lookup, "MESH_HYBRID_TOPO_CACHE") {
            cfg.topo_cache = if is_off(&raw) {
                TopoCacheMode::Off
            } else {
                // `auto`, `on`, and unknown values keep the safe automatic mode.
                let _ = is_on_or_auto(&raw);
                TopoCacheMode::Auto
            };
        }

        if let Some(raw) = env_nonempty(&mut lookup, "MESH_HYBRID_BARRIER_FUSION") {
            cfg.barrier_fusion = !is_off(&raw);
        }

        if let Some(raw) = env_nonempty(&mut lookup, "MESH_HYBRID_MAX_INFLIGHT") {
            cfg.max_inflight = parse_max_inflight(&raw);
        }

        let scratch_raw = env_nonempty(&mut lookup, "ATOLE_MH_SCRATCH_MB")
            .or_else(|| env_nonempty(&mut lookup, "MESH_HYBRID_SCRATCH_MB"));
        if let Some(raw) = scratch_raw {
            cfg.scratch_mb = parse_scratch_mb(&raw);
        }

        if let Some(raw) = env_nonempty(&mut lookup, "MESH_HYBRID_CAPTURE") {
            cfg.capture = matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true"
            );
        }

        cfg
    }

    /// Applies the typed tuning to the in-process engine (`mh-emu`) before the
    /// engine reads its one-time environment switches. Everything is
    /// idempotent; call this before `atole_mh::init`.
    pub fn apply(&self) {
        crate::set_topo_cache_enabled_override(Some(self.topo_cache.enabled()));
        crate::set_barrier_fusion_override(Some(self.barrier_fusion));
        crate::set_max_inflight_override(Some(self.max_inflight.min(MAX_MAX_INFLIGHT)));
        crate::set_scratch_pool_mb_override(Some(
            self.scratch_mb.clamp(MIN_SCRATCH_MB, MAX_SCRATCH_MB),
        ));
        // `mh-emu::cache::capture_enabled` reads this environment variable once
        // through a `OnceLock`; pin it before the engine is initialized so
        // timed runs stay strictly capture-off unless explicitly opted in.
        let capture = if self.capture { "1" } else { "0" };
        if let Some(existing) = std::env::var_os("MESH_HYBRID_CAPTURE") {
            if existing == OsStr::new(capture) {
                return;
            }
        }
        std::env::set_var("MESH_HYBRID_CAPTURE", capture);
    }

    pub fn scratch_bytes(&self) -> u64 {
        u64::from(self.scratch_mb.clamp(MIN_SCRATCH_MB, MAX_SCRATCH_MB)) << 20
    }

    pub fn scratch_mib(&self) -> u64 {
        u64::from(self.scratch_mb.clamp(MIN_SCRATCH_MB, MAX_SCRATCH_MB))
    }
}

fn parse_max_inflight(raw: &str) -> u32 {
    let t = raw.trim();
    if is_off(t) {
        return 0;
    }
    match t.parse::<u32>() {
        Ok(n) if (1..=MAX_MAX_INFLIGHT).contains(&n) => n,
        Ok(0) => 0,
        _ => DEFAULT_MAX_INFLIGHT,
    }
}

fn parse_scratch_mb(raw: &str) -> u32 {
    let t = raw.trim();
    if is_off(t) || t.eq_ignore_ascii_case("auto") {
        return DEFAULT_SCRATCH_MB;
    }
    match t.parse::<u32>() {
        Ok(mb) => mb.clamp(MIN_SCRATCH_MB, MAX_SCRATCH_MB),
        Err(_) => DEFAULT_SCRATCH_MB,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning(pairs: &[(&str, &str)]) -> MeshTuning {
        MeshTuning::from_lookup(|key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn defaults_are_vega8_production_values() {
        let cfg = MeshTuning::default();
        assert_eq!(cfg.topo_cache, TopoCacheMode::Auto);
        assert!(cfg.barrier_fusion);
        assert_eq!(cfg.max_inflight, 12);
        assert_eq!(cfg.scratch_mb, 96);
        assert!(!cfg.capture);
        assert_eq!(cfg.scratch_bytes(), 96 << 20);
        assert_eq!(tuning(&[]), cfg);
    }

    #[test]
    fn env_parses_modes_and_clamps() {
        let cfg = tuning(&[
            ("MESH_HYBRID_TOPO_CACHE", "off"),
            ("MESH_HYBRID_BARRIER_FUSION", "0"),
            ("MESH_HYBRID_MAX_INFLIGHT", "off"),
            ("MESH_HYBRID_SCRATCH_MB", "999"),
            ("MESH_HYBRID_CAPTURE", "true"),
        ]);
        assert_eq!(cfg.topo_cache, TopoCacheMode::Off);
        assert!(!cfg.barrier_fusion);
        assert_eq!(cfg.max_inflight, 0);
        assert_eq!(cfg.scratch_mb, MAX_SCRATCH_MB);
        assert!(cfg.capture);

        let clamped = tuning(&[("ATOLE_MH_SCRATCH_MB", "1")]);
        assert_eq!(clamped.scratch_mb, MIN_SCRATCH_MB);

        let auto = tuning(&[
            ("MESH_HYBRID_TOPO_CACHE", "auto"),
            ("MESH_HYBRID_MAX_INFLIGHT", "256"),
            ("MESH_HYBRID_SCRATCH_MB", "auto"),
        ]);
        assert_eq!(auto.topo_cache, TopoCacheMode::Auto);
        assert_eq!(auto.max_inflight, 256);
        assert_eq!(auto.scratch_mb, DEFAULT_SCRATCH_MB);
    }

    #[test]
    fn atole_scratch_env_takes_precedence() {
        let cfg = tuning(&[
            ("ATOLE_MH_SCRATCH_MB", "112"),
            ("MESH_HYBRID_SCRATCH_MB", "160"),
        ]);
        assert_eq!(cfg.scratch_mb, 112);
    }
}

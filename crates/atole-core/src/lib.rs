//! Core runtime configuration, Agility SDK selection, and native mesh bridge.

pub mod agility;
pub mod mesh;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub capture_enabled: bool,
    pub skip_shadow_mesh_far: bool,
    pub enable_amd_guarded_shaders: bool,
    pub enable_dxr_fallback: bool,
    pub memory_watchdog_limit_mb: u64,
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
        }
    }
}

impl RuntimeConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("ATOLE_CAPTURE") {
            cfg.capture_enabled = v == "1" || v.eq_ignore_ascii_case("true");
        }
        if let Ok(v) = std::env::var("ATOLE_SKIP_SHADOW_MESH") {
            cfg.skip_shadow_mesh_far = v.eq_ignore_ascii_case("far") || v == "1";
        }
        if let Ok(v) = std::env::var("ATOLE_GUARDED_SHADERS") {
            cfg.enable_amd_guarded_shaders = v != "0" && !v.eq_ignore_ascii_case("false");
        }
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_safe_for_vega8_uma() {
        let cfg = RuntimeConfig::default();
        assert!(!cfg.capture_enabled, "scored runs must default to capture-off");
        assert!(cfg.skip_shadow_mesh_far);
        assert!(cfg.enable_amd_guarded_shaders);
        assert!(cfg.enable_dxr_fallback);
        assert_eq!(cfg.memory_watchdog_limit_mb, 28_672);
    }
}

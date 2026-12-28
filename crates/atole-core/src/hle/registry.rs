//! Table of every function the runtime implements.

use std::sync::OnceLock;

use super::{apu, audio, d3d12x, dstorage, files, gameinput, kernel, lifecycle, stubs, xg, xgameruntime, xmem};

/// One function we implement, under the name the title imports (`#n` for an
/// ordinal).
#[derive(Debug, Clone, Copy)]
pub struct HleExport {
    pub name: &'static str,
    pub address: usize,
}

/// A group of implementations and the DLL names they answer for.
#[derive(Debug)]
pub struct HleModule {
    /// Human-readable name, e.g. `"kernel"`.
    pub name: &'static str,
    /// Lower-case DLL names served. A trailing `*` matches a prefix, which
    /// covers versioned API sets.
    pub dlls: &'static [&'static str],
    pub exports: Vec<HleExport>,
}

impl HleModule {
    pub fn serves(&self, dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        self.dlls
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => dll.starts_with(prefix),
                None => dll == *pattern,
            })
    }
}

static REGISTRY: OnceLock<Vec<HleModule>> = OnceLock::new();

/// All modules we implement.
pub fn registry() -> &'static [HleModule] {
    REGISTRY
        .get_or_init(|| {
            vec![
                kernel::module(),
                lifecycle::module(),
                files::module(),
                xmem::module(),
                d3d12x::module(),
                xgameruntime::module(),
                xg::module(),
                dstorage::module(),
                apu::module(),
                audio::module(),
                gameinput::module(),
                stubs::module(),
            ]
        })
        .as_slice()
}

/// Whether any HLE module serves `dll`.
pub fn serves(dll: &str) -> bool {
    registry().iter().any(|m| m.serves(dll))
}

/// Looks up an HLE implementation of `dll!name` (or `#ordinal`).
pub fn lookup(dll: &str, name: &str) -> Option<usize> {
    registry()
        .iter()
        .filter(|m| m.serves(dll))
        .flat_map(|m| m.exports.iter())
        .find(|e| e.name == name)
        .map(|e| e.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_and_lookup_cover_required_modules() {
        assert!(serves("xmem.dll"));
        assert!(serves("XMEM.DLL"));
        assert!(serves("d3d12_xs.dll"));
        assert!(serves("kernel32.dll"));
        assert!(serves("api-ms-win-core-libraryloader-l1-2-0.dll"));
        assert!(serves("xgameruntime.dll"));
        assert!(serves("xg_xs.dll"));
        assert!(serves("xapu.dll"));
        assert!(serves("gameinput.dll"));
        assert!(!serves("atole-unknown.dll"));

        assert!(lookup("xgameruntime.dll", "QueryApiImpl").is_some());
        assert!(lookup("xgameruntime.dll", "XGameRuntimeInitialize").is_some());
        assert!(lookup("xmem.dll", "XMemAlloc").is_some());
        assert!(lookup("xmem.dll", "XMemVirtualAlloc").is_some());
        assert!(lookup("d3d12_xs.dll", "D3D12ConfigureVirtualMemoryX").is_some());
        assert!(lookup("d3d12_xs.dll", "D3D12XboxCreateDevice").is_some());
        assert!(lookup("d3d12_xs.dll", "IID_ID3D12Device").is_some());
        assert!(lookup("kernel32.dll", "GetProcAddress").is_some());
        assert!(lookup("xapu.dll", "XApuConnect").is_some());
        assert!(lookup("xapu.dll", "XApuGetResultCount").is_some());
        assert!(lookup("gameinput.dll", "#1").is_some());
        assert!(lookup("xmem.dll", "XGCreateTextureComputer").is_none());
        assert!(lookup("xmem.dll", "NoSuchExport").is_none());
    }

    #[test]
    fn every_module_has_at_least_one_export() {
        for module in registry() {
            assert!(!module.exports.is_empty(), "{} has no exports", module.name);
            for export in &module.exports {
                assert_ne!(export.address, 0, "{}!{} is null", module.name, export.name);
            }
        }
        let names: Vec<_> = registry().iter().map(|m| m.name).collect();
        for required in ["kernel", "xmem", "d3d12x", "xgameruntime", "apu", "stubs"] {
            assert!(names.contains(&required), "missing module {required}");
        }
    }
}

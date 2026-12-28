//! HLE registry, host pass-through policy, and minimal Xbox/Win32 shims ported
//! from `refs/vodka` `larp-hle`.

pub mod audio;
pub(crate) mod apu;
mod d3d12x;
mod display;
pub(crate) mod dstorage;
pub mod events;
pub mod files;
pub mod gameinput;
mod host;
mod kernel;
pub(crate) mod lifecycle;
mod registry;
pub mod runtime;
mod speech;
mod storage;
pub(crate) mod xg;
#[allow(dead_code)]
pub(crate) mod xg_texture;
mod stubs;
mod xasync;
mod xgame;
mod xgameruntime;
mod xgamesave;
pub(crate) mod xmem;
mod xnetworking;
mod xpackage;
pub(crate) mod xstore;
mod xsystem;
mod xuser;

pub use host::HostPolicy;
pub use registry::{lookup, registry, serves, HleExport, HleModule};

use crate::loader::{ImportResolver, Provenance, Resolution};
use crate::pe::ImportSymbol;

/// Resolves a title's imports against our runtime and the host.
#[derive(Debug, Clone, Default)]
pub struct HleResolver {
    pub host: HostPolicy,
}

impl HleResolver {
    pub fn new(host: HostPolicy) -> Self {
        Self { host }
    }

    /// Where an import would come from, without binding anything.
    pub fn classify(&self, dll: &str, symbol: &ImportSymbol) -> Option<Provenance> {
        match self.resolve(dll, symbol) {
            Resolution::Found { provenance, .. } => Some(provenance),
            Resolution::Missing => None,
        }
    }
}

impl ImportResolver for HleResolver {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        // Ordinal imports look up `#n`.
        if let Some(address) = registry::lookup(dll, &symbol.to_string()) {
            return Resolution::Found {
                address,
                provenance: Provenance::Hle,
            };
        }
        match self.host.resolve(dll, symbol) {
            Some(address) => Resolution::Found {
                address,
                provenance: Provenance::Host,
            },
            None => Resolution::Missing,
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_globals() -> MutexGuard<'static, ()> {
        GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::Resolution;

    fn name(text: &str) -> ImportSymbol {
        ImportSymbol::Name {
            hint: 0,
            name: text.to_owned(),
        }
    }

    #[test]
    fn resolver_prefers_hle_then_host_then_missing() {
        let resolver = HleResolver::new(HostPolicy::default_policy());

        let resolved = resolver.resolve("xmem.dll", &name("XMemAlloc"));
        match resolved {
            Resolution::Found {
                address,
                provenance: Provenance::Hle,
            } => assert_eq!(address, lookup("xmem.dll", "XMemAlloc").unwrap_or(0)),
            other => panic!("expected HLE resolution, got {other:?}"),
        }

        assert!(matches!(
            resolver.classify("d3d12_xs.dll", &name("D3D12XboxCreateDevice")),
            Some(Provenance::Hle)
        ));
        assert!(matches!(
            resolver.classify("gameinput.dll", &ImportSymbol::Ordinal(1)),
            Some(Provenance::Hle)
        ));

        assert!(matches!(
            resolver.classify("kernel32.dll", &name("GetCurrentProcessId")),
            Some(Provenance::Host)
        ));

        assert!(matches!(
            resolver.resolve("xmem.dll", &name("DefinitelyNotAnExport")),
            Resolution::Missing
        ));
        assert!(resolver
            .classify("atole.unknown.dll", &name("DefinitelyNotAnExport"))
            .is_none());
    }

    #[test]
    fn resolver_host_policy_none_blocks_host_but_keeps_hle() {
        let resolver = HleResolver::new(HostPolicy::none());
        assert!(resolver
            .classify("kernel32.dll", &name("GetCurrentProcessId"))
            .is_none());
        assert!(matches!(
            resolver.classify("xmem.dll", &name("XMemAlloc")),
            Some(Provenance::Hle)
        ));
    }
}

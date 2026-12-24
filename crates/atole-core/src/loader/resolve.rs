//! How imports get their addresses.
//!
//! Ported from `refs/vodka` `crates/larp-loader/src/resolve.rs` (v0.9.2) with
//! the deterministic binding planner kept pure for unit tests.

use crate::pe::{ImageInfo, ImportSymbol};

/// Who provides a bound import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provenance {
    /// Our implementation of the console API.
    Hle,
    /// The host's own implementation.
    Host,
    /// A DLL the title ships, mapped like the executable.
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Found { address: usize, provenance: Provenance },
    /// Nobody implements it; the loader installs a reporting stub.
    Missing,
}

/// Supplies an address for each `dll!symbol` the title imports.
///
/// `dll` is passed exactly as written in the image; implementations should
/// compare case-insensitively.
pub trait ImportResolver {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingImport {
    pub dll: String,
    pub symbol: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BindReport {
    pub hle: usize,
    pub host: usize,
    pub title: usize,
    pub missing: Vec<MissingImport>,
}

/// One unresolved import together with the IAT slot that receives its stub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingBinding {
    pub slot_rva: u32,
    pub dll: String,
    pub symbol: ImportSymbol,
}

/// Plans every binding in encounter order: imports, then delay imports.
///
/// Returns the resolved `(iat_slot_rva, address)` pairs and the report; the
/// unresolved entries keep their IAT slot RVA so callers can install stubs.
pub(crate) fn plan_bindings_detailed(
    info: &ImageInfo,
    resolver: &dyn ImportResolver,
) -> (Vec<(u32, usize)>, BindReport, Vec<MissingBinding>) {
    let mut slots = Vec::with_capacity(info.import_count());
    let mut report = BindReport::default();
    let mut missing = Vec::new();
    for module in info.imports.iter().chain(&info.delay_imports) {
        for entry in &module.entries {
            match resolver.resolve(&module.dll, &entry.symbol) {
                Resolution::Found {
                    address,
                    provenance,
                } => {
                    match provenance {
                        Provenance::Hle => report.hle += 1,
                        Provenance::Host => report.host += 1,
                        Provenance::Title => report.title += 1,
                    }
                    slots.push((entry.iat_slot_rva, address));
                }
                Resolution::Missing => {
                    report.missing.push(MissingImport {
                        dll: module.dll.clone(),
                        symbol: entry.symbol.to_string(),
                    });
                    missing.push(MissingBinding {
                        slot_rva: entry.iat_slot_rva,
                        dll: module.dll.clone(),
                        symbol: entry.symbol.clone(),
                    });
                }
            }
        }
    }
    (slots, report, missing)
}

/// Pure deterministic binding plan for `info` against `resolver`.
pub fn plan_bindings(
    info: &ImageInfo,
    resolver: &dyn ImportResolver,
) -> (Vec<(u32, usize)>, BindReport) {
    let (slots, report, _) = plan_bindings_detailed(info, resolver);
    (slots, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::{ImportEntry, ImportModule};

    struct FakeResolver;

    impl ImportResolver for FakeResolver {
        fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
            match dll {
                "kernel32.dll" => match symbol {
                    ImportSymbol::Name { name, .. } if name.as_str() == "CreateFileW" => {
                        Resolution::Found {
                            address: 0x1111,
                            provenance: Provenance::Hle,
                        }
                    }
                    ImportSymbol::Ordinal(7) => Resolution::Found {
                        address: 0x2222,
                        provenance: Provenance::Host,
                    },
                    _ => Resolution::Missing,
                },
                "xboxkrnl.exe" => Resolution::Missing,
                "d3d12_xs.dll" => match symbol {
                    ImportSymbol::Name { name, .. } if name.as_str() == "D3D12XboxCreateDevice" => {
                        Resolution::Found {
                            address: 0x3333,
                            provenance: Provenance::Title,
                        }
                    }
                    _ => Resolution::Missing,
                },
                _ => Resolution::Missing,
            }
        }
    }

    fn entry(rva: u32, symbol: ImportSymbol) -> ImportEntry {
        ImportEntry {
            symbol,
            iat_slot_rva: rva,
        }
    }

    fn named(name: &str) -> ImportSymbol {
        ImportSymbol::Name {
            hint: 0,
            name: name.to_owned(),
        }
    }

    #[test]
    fn plan_bindings_is_deterministic_across_imports_and_delay_imports() {
        let info = ImageInfo {
            imports: vec![
                ImportModule {
                    dll: "kernel32.dll".to_owned(),
                    entries: vec![
                        entry(0x200, named("CreateFileW")),
                        entry(0x208, ImportSymbol::Ordinal(7)),
                    ],
                },
                ImportModule {
                    dll: "xboxkrnl.exe".to_owned(),
                    entries: vec![entry(0x210, named("NtQuery"))],
                },
            ],
            delay_imports: vec![ImportModule {
                dll: "d3d12_xs.dll".to_owned(),
                entries: vec![
                    entry(0x300, named("D3D12XboxCreateDevice")),
                    entry(0x308, ImportSymbol::Ordinal(3)),
                ],
            }],
            ..ImageInfo::default()
        };

        let first = plan_bindings(&info, &FakeResolver);
        let second = plan_bindings(&info, &FakeResolver);
        assert_eq!(first, second);

        let (slots, report) = first;
        assert_eq!(
            slots,
            vec![(0x200, 0x1111), (0x208, 0x2222), (0x300, 0x3333)]
        );
        assert_eq!(
            report,
            BindReport {
                hle: 1,
                host: 1,
                title: 1,
                missing: vec![
                    MissingImport {
                        dll: "xboxkrnl.exe".to_owned(),
                        symbol: "NtQuery".to_owned(),
                    },
                    MissingImport {
                        dll: "d3d12_xs.dll".to_owned(),
                        symbol: "#3".to_owned(),
                    },
                ],
            }
        );

        let (_, _, missing) = plan_bindings_detailed(&info, &FakeResolver);
        let missing_slots: Vec<(u32, &str)> = missing
            .iter()
            .map(|m| (m.slot_rva, m.dll.as_str()))
            .collect();
        assert_eq!(
            missing_slots,
            vec![(0x210, "xboxkrnl.exe"), (0x308, "d3d12_xs.dll")]
        );
    }
}

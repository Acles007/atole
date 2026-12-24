//! Raw C ABI bindings, COM vtables, GUID map, and dynamic DLL loader for
//! `System32\d3d12.dll` and `dxcompiler.dll`.
//!
//! Strict invariant: NO static imports from `d3d12.dll` or `dxcompiler.dll`.
//! Only `windows-sys` loader/memory/foundation primitives are used, and all
//! D3D12/DXC entrypoints are resolved at runtime via `LoadLibraryExW` and
//! `GetProcAddress`.

pub mod com;
pub mod dxc;
pub mod guids;
pub mod loader;
pub mod types;
pub mod vtables;

pub use com::{ComInterface, ComPtr};
pub use dxc::DxcSession;
pub use loader::{DxcLoader, RealD3D12, RealDxgi};
pub use windows_sys::core::{GUID, HRESULT};

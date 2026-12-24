//! Title PE image loader ported from `refs/vodka` `larp-loader` v0.9.2.
//!
//! This is the Hito 2 bootstrap subset: prepare a patched copy of the title
//! image, map it with the Windows loader, bind imports (host, HLE, title DLLs
//! or reporting stubs), and start the entry point on a thread with the
//! requested stack size. Hooks, detours, crash diagnostics and thread
//! notifications stay in Hito 3.

mod prepare;
mod resolve;
mod threads;
mod thunks;
mod tls;
mod windows;

use std::fmt;

pub use prepare::{PreparedImage, prepare};
pub use resolve::{
    BindReport, ImportResolver, MissingImport, Provenance, Resolution, plan_bindings,
};
pub use thunks::{ImportSite, UnimplementedPolicy, stub_bytes};
pub use tls::title_tls_index;
pub(crate) use threads::attach_notifications;
pub(crate) use tls::current_thread_block;
pub use windows::{
    LoadedImage, WithTitleDlls, load, load_title_dll, load_title_dlls,
};

/// `DLL_PROCESS_ATTACH`, for TLS callbacks and `DllMain`.
pub const DLL_PROCESS_ATTACH: u32 = 1;
/// `DLL_PROCESS_DETACH`, for TLS callbacks and `DllMain`.
pub const DLL_PROCESS_DETACH: u32 = 0;

#[derive(Debug)]
pub enum LoaderError {
    Pe(crate::pe::PeError),
    Io(std::io::Error),
    Policy(crate::policy::PolicyError),
    Patch(&'static str),
    Load(String),
    Slot(String),
    Thread(String),
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pe(err) => write!(f, "{err}"),
            Self::Io(err) => write!(f, "{err}"),
            Self::Policy(err) => write!(f, "{err}"),
            Self::Patch(msg) => write!(f, "cannot patch image: {msg}"),
            Self::Load(msg) => write!(f, "{msg}"),
            Self::Slot(msg) => write!(f, "{msg}"),
            Self::Thread(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for LoaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pe(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Policy(err) => Some(err),
            Self::Patch(_) | Self::Load(_) | Self::Slot(_) | Self::Thread(_) => None,
        }
    }
}

impl From<crate::pe::PeError> for LoaderError {
    fn from(value: crate::pe::PeError) -> Self {
        Self::Pe(value)
    }
}

impl From<std::io::Error> for LoaderError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<crate::policy::PolicyError> for LoaderError {
    fn from(value: crate::policy::PolicyError) -> Self {
        Self::Policy(value)
    }
}

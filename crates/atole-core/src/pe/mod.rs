//! Read-only PE32+ image parsing ported from `refs/vodka` `larp-pe`.

pub mod image;
pub mod layout;

pub use image::{
    CodeViewInfo, ExportInfo, ImageInfo, ImportEntry, ImportModule, ImportSymbol, SectionInfo,
    TlsInfo,
};

/// `IMAGE_FILE_MACHINE_AMD64`.
pub const MACHINE_AMD64: u16 = 0x8664;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeError {
    Unsupported(String),
    Malformed(String),
}

impl std::fmt::Display for PeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeError::Unsupported(msg) => write!(f, "unsupported image: {msg}"),
            PeError::Malformed(msg) => write!(f, "malformed image: {msg}"),
        }
    }
}

impl std::error::Error for PeError {}

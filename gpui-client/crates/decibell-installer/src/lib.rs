//! Native Windows installer and uninstaller for Decibell (`decibell-setup.exe`) and its
//! self-extracting payload packer (`decibell-pack`).

pub mod args;
pub mod payload;

#[cfg(windows)]
pub mod ops;
#[cfg(windows)]
pub mod ui;

/// The version baked into the stub binary at compile time (used when running as an uninstaller
/// or when no payload trailer is attached).
pub const BUILD_VERSION: &str = env!("DECIBELL_INSTALLER_VERSION");

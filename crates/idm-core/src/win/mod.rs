//! Windows-specific file primitives the engine depends on.
//!
//! Kept together so the `unsafe` surface is small, auditable, and covered by
//! tests, rather than scattered through the writer and the journal.

pub mod credentials;
mod identity;
pub mod network;
pub mod power;
pub mod prealloc;
pub mod privilege;
pub mod volume;

pub use credentials::{Credential, Entry as CredentialEntry, Secret, Vault, VaultError};
pub use identity::FileIdentity;
pub use network::net_fingerprint;
pub use prealloc::{PreallocOptions, Preallocation, WriteMode};
pub use volume::VolumeCaps;

/// A NUL-terminated UTF-16 buffer, as every wide Win32 entry point wants.
#[cfg(windows)]
pub(crate) fn wide(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// As [`wide`], for a file, which may be deeper than Windows' old limit.
///
/// The standard library does this for every file it opens, so without it here
/// a download could be written whole and then not be given its name.
#[cfg(windows)]
pub(crate) fn wide_file(path: &std::path::Path) -> Vec<u16> {
    /// 260, less the short name Windows keeps room for in a folder.
    const OLD_LIMIT: usize = 248;
    let plain = wide(path);
    if plain.len() < OLD_LIMIT {
        return plain;
    }
    let Ok(whole) = std::path::absolute(path) else { return plain };
    let Some(text) = whole.to_str() else { return plain };
    if text.starts_with(r"\\?\") || text.starts_with(r"\\.\") {
        return plain;
    }
    let long = match text.strip_prefix(r"\\") {
        Some(share) => format!(r"\\?\UNC\{share}"),
        None => format!(r"\\?\{text}"),
    };
    wide(std::path::Path::new(&long))
}

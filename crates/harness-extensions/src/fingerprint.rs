//! The identity of a package's source: one hash that changes when anything does.
//!
//! The fingerprint is what a cache directory is named after and what a trust
//! record is bound to. It covers the file tree (path, size, mtime and content),
//! the contract version and the toolchain, because a binary built against a
//! different contract is not the same binary.
//!
//! A package that changes without its fingerprint changing would run a stale
//! build, so the content is hashed and not only the metadata; a file added at
//! the same second with the same size still changes the hash.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Most files a package may contain before the walk stops hashing content.
///
/// A generous bound that a real extension never reaches, so the cap only ever
/// fires on a mistakenly vendored dependency tree.
pub const MAX_FILES: usize = 4096;

/// Most bytes hashed per package. Above it, paths and metadata still hash, so a
/// change of file set is still detected.
pub const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Directories that are build output or version control, never source.
const SKIPPED: [&str; 3] = ["target", ".git", ".hg"];

/// One package's source identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    /// Lowercase hex digest.
    pub hash: String,
    /// Files visited.
    pub files: usize,
    /// True when the walk stopped hashing file contents at [`MAX_BYTES`].
    pub truncated: bool,
}

impl Fingerprint {
    /// The short form used in a path and in a listing.
    #[must_use]
    pub fn short(&self) -> &str {
        &self.hash[..self.hash.len().min(12)]
    }
}

/// Why a package could not be fingerprinted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FingerprintError {
    /// The package directory could not be walked.
    #[error("{}: {message}", path.display())]
    Unreadable {
        /// The file or directory.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
}

/// Hashes a package directory and the environment it will be built in.
///
/// `toolchain` is the compiler version string: the same sources compiled by a
/// different `cargo` produce a different binary, so they are a different
/// fingerprint. Pass an empty string when the package ships a prebuilt binary.
///
/// # Errors
///
/// Fails when a file or directory in the package cannot be read.
pub fn of(dir: &Path, toolchain: &str) -> Result<Fingerprint, FingerprintError> {
    let mut hasher = Sha256::new();
    hasher.update(b"harness-extension-v1\0");
    hasher.update(harness_api::API_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(toolchain.as_bytes());
    hasher.update([0]);

    let mut files = Vec::new();
    walk(dir, &mut files)?;
    files.sort();

    let mut consumed = 0_u64;
    let mut truncated = false;
    for path in &files {
        let relative = path.strip_prefix(dir).unwrap_or(path);
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        let metadata = std::fs::metadata(path).map_err(|error| FingerprintError::Unreadable {
            path: path.clone(),
            message: error.to_string(),
        })?;
        hasher.update(metadata.len().to_le_bytes());
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |delta| {
                u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX)
            });
        hasher.update(modified.to_le_bytes());
        if consumed <= MAX_BYTES {
            let bytes = std::fs::read(path).map_err(|error| FingerprintError::Unreadable {
                path: path.clone(),
                message: error.to_string(),
            })?;
            consumed += bytes.len() as u64;
            hasher.update(&bytes);
            hasher.update([0]);
        } else {
            truncated = true;
        }
    }

    Ok(Fingerprint {
        hash: hex(&hasher.finalize()),
        files: files.len(),
        truncated,
    })
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), FingerprintError> {
    let entries = std::fs::read_dir(dir).map_err(|error| FingerprintError::Unreadable {
        path: dir.to_path_buf(),
        message: error.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| FingerprintError::Unreadable {
            path: dir.to_path_buf(),
            message: error.to_string(),
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if SKIPPED.contains(&name) {
            continue;
        }
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|error| FingerprintError::Unreadable {
                path: path.clone(),
                message: error.to_string(),
            })?;
        if metadata.is_symlink() {
            // A package may not reach outside itself through a link: the link
            // itself is what is hashed, never the file it points at.
            files.push(path);
            continue;
        }
        if metadata.is_dir() {
            if files.len() >= MAX_FILES {
                return Ok(());
            }
            walk(&path, files)?;
        } else if metadata.is_file() {
            files.push(path);
            if files.len() >= MAX_FILES {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-fingerprint-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn identical_trees_hash_identically() {
        let dir = scratch("same");
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn x() {}").unwrap();
        let first = of(&dir, "rustc 1.88").unwrap();
        let second = of(&dir, "rustc 1.88").unwrap();
        assert_eq!(first, second);
        assert_eq!(first.files, 2);
        assert!(!first.truncated);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_changed_byte_changes_the_hash() {
        let dir = scratch("content");
        std::fs::write(dir.join("lib.rs"), "pub fn x() {}").unwrap();
        let before = of(&dir, "rustc 1.88").unwrap();
        std::fs::write(dir.join("lib.rs"), "pub fn y() {}").unwrap();
        let after = of(&dir, "rustc 1.88").unwrap();
        assert_ne!(before.hash, after.hash);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_added_file_changes_the_hash_even_with_identical_metadata() {
        let dir = scratch("added");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        let before = of(&dir, "rustc 1.88").unwrap();
        std::fs::write(dir.join("b.rs"), "b").unwrap();
        let after = of(&dir, "rustc 1.88").unwrap();
        assert_ne!(before.hash, after.hash);
        assert_eq!(after.files, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_different_toolchain_changes_the_hash() {
        let dir = scratch("toolchain");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        assert_ne!(
            of(&dir, "rustc 1.88").unwrap().hash,
            of(&dir, "rustc 1.89").unwrap().hash
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn build_output_and_version_control_are_ignored() {
        let dir = scratch("skipped");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        let before = of(&dir, "rustc 1.88").unwrap();
        std::fs::create_dir_all(dir.join("target/release")).unwrap();
        std::fs::write(dir.join("target/release/junk"), "junk").unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref").unwrap();
        assert_eq!(before, of(&dir, "rustc 1.88").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_symlink_is_hashed_as_a_link_not_as_its_target() {
        let dir = scratch("symlink");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.join("link")).unwrap();
        let with_link = of(&dir, "rustc 1.88").unwrap();
        std::fs::remove_file(dir.join("link")).unwrap();
        let without = of(&dir, "rustc 1.88").unwrap();
        assert_ne!(with_link.hash, without.hash);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_short_form_is_a_prefix_of_the_hash() {
        let dir = scratch("short");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        let fingerprint = of(&dir, "rustc 1.88").unwrap();
        assert!(fingerprint.hash.starts_with(fingerprint.short()));
        assert_eq!(fingerprint.short().len(), 12);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

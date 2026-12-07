//! The identity of a package's source: one hash that changes when anything does.
//!
//! The fingerprint is what a cache directory is named after and what a trust
//! record is bound to. It covers the file tree (path, size, mtime and content),
//! the contract version and the toolchain, because a binary built against a
//! different contract is not the same binary.
//!
//! A package that changes without its fingerprint changing would run a stale
//! build, so the content is hashed and not only the metadata; a file added at
//! the same second with the same size still changes the hash. The walk refuses a
//! package that is too large to hash whole rather than returning a digest over
//! only part of it — an approval must cover every byte that will be compiled.
//!
//! A symlink is hashed as the link (its target text), never as its target: a
//! package could otherwise point at `/dev/zero`, at a file it does not own, or at
//! something that changes after the user approved it.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Most files a package may contain.
///
/// A real extension is a crate; the cap only ever fires on a mistakenly vendored
/// dependency tree. It is a refusal, not a truncation: a digest over part of a
/// package would let the rest change after it was approved.
pub const MAX_FILES: usize = 4096;

/// Most bytes hashed per package. Above it the package is refused for the same
/// reason as [`MAX_FILES`].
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
    /// The package holds more files than [`MAX_FILES`].
    #[error("the package contains more than {limit} files; it is too large to fingerprint whole")]
    TooManyFiles {
        /// The cap.
        limit: usize,
    },
    /// The package holds more bytes than [`MAX_BYTES`].
    #[error("the package contains more than {limit} bytes; it is too large to fingerprint whole")]
    TooLarge {
        /// The cap.
        limit: u64,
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
    for path in &files {
        let relative = path.strip_prefix(dir).unwrap_or(path);
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        let metadata =
            std::fs::symlink_metadata(path).map_err(|error| FingerprintError::Unreadable {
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
        if metadata.is_symlink() {
            // The link is the package's content; following it would hash a file
            // the package does not own, and could block on a device or a pipe.
            let target =
                std::fs::read_link(path).map_err(|error| FingerprintError::Unreadable {
                    path: path.clone(),
                    message: error.to_string(),
                })?;
            hasher.update(target.to_string_lossy().as_bytes());
            hasher.update([0]);
            continue;
        }
        let bytes = std::fs::read(path).map_err(|error| FingerprintError::Unreadable {
            path: path.clone(),
            message: error.to_string(),
        })?;
        consumed += bytes.len() as u64;
        if consumed > MAX_BYTES {
            return Err(FingerprintError::TooLarge { limit: MAX_BYTES });
        }
        hasher.update(&bytes);
        hasher.update([0]);
    }

    Ok(Fingerprint {
        hash: hex(&hasher.finalize()),
        files: files.len(),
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
        if metadata.is_dir() {
            walk(&path, files)?;
        } else if metadata.is_file() || metadata.is_symlink() {
            files.push(path);
        }
        // A socket, a FIFO or a device node is not source and is not counted.
        if files.len() > MAX_FILES {
            return Err(FingerprintError::TooManyFiles { limit: MAX_FILES });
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
        std::os::unix::fs::symlink("/etc/hosts", dir.join("link")).unwrap();
        let other_target = of(&dir, "rustc 1.88").unwrap();
        assert_ne!(with_link.hash, other_target.hash);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_to_a_device_is_never_opened() {
        let dir = scratch("device-link");
        std::fs::write(dir.join("a.rs"), "a").unwrap();
        std::os::unix::fs::symlink("/dev/zero", dir.join("zero")).unwrap();
        // Reading the target would never return; hashing the link text does.
        assert!(of(&dir, "rustc 1.88").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_package_with_too_many_files_is_refused_instead_of_partly_hashed() {
        let dir = scratch("too-many");
        for index in 0..=MAX_FILES {
            std::fs::write(dir.join(format!("file-{index}")), "").unwrap();
        }
        assert!(matches!(
            of(&dir, "rustc 1.88"),
            Err(FingerprintError::TooManyFiles { .. })
        ));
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

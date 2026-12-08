//! Filesystem primitives the engine's persistence uses.
//!
//! Everything the harness writes is written the same way: to a private directory
//! (`0700`), through a temporary file that is renamed into place, and with
//! user-only permissions. A crash therefore leaves either the old file or the new
//! one, never a truncated one — the rule session transcripts, the trust store and
//! build markers all rely on.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Creates a directory readable only by the current user.
///
/// # Errors
///
/// Fails when the directory cannot be created.
pub fn create_private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|error| format!("{}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

/// Writes `bytes` to `path` atomically, with user-only permissions.
///
/// # Errors
///
/// Fails when the parent directory is missing or the write/rename fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let temporary = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .map_or_else(|| "file".into(), |name| name.to_string_lossy()),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("{}: {error}", path.display()))
}

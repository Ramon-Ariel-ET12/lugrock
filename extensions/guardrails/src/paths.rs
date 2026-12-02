//! Path resolution, the workspace boundary, and the sensitive-file floor.
//!
//! Two distinct jobs live here:
//!
//! * **Resolution** turns a word from a command into the path the kernel would
//!   open: `~` and a relative path are resolved against the effective working
//!   directory, `.`/`..` are removed, and an existing path is canonicalized so a
//!   symlink cannot smuggle `/etc/passwd` past a rule written for `/tmp`.
//! * **Classification** decides what that real path means: inside the workspace,
//!   inside the session scratch directory, a system location, or outside both —
//!   and whether it is sensitive.
//!
//! The sensitive floor is enforced before any user rule, so no configuration can
//! grant access to a private key or a `.env` file. Two detectors back it:
//! path patterns (names, directories, extensions) and a content sniff of the
//! first 16 KiB of a file that is about to be read, which catches a secret stored
//! under an innocent name. The sniff is a heuristic, not a proof: redaction of
//! tool output is the second line, and the documentation says plainly that
//! neither is a sandbox.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use crate::glob;

/// Where a path sits relative to the authorized areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// Inside the workspace root.
    Workspace,
    /// Inside the session's private temporary directory.
    Scratch,
    /// A system location (writing there is always refused).
    System,
    /// Anywhere else.
    Outside,
}

/// Classifies a resolved path.
#[must_use]
pub fn location(path: &Path, workspace: &Path, scratch: &Path) -> Location {
    if path.starts_with(workspace) {
        Location::Workspace
    } else if path.starts_with(scratch) {
        Location::Scratch
    } else if is_system(path) {
        Location::System
    } else {
        Location::Outside
    }
}

/// Device and pipe paths that are always writable and never interesting.
#[must_use]
pub fn is_benign_device(path: &Path) -> bool {
    matches!(
        path.to_str().unwrap_or_default(),
        "/dev/null" | "/dev/zero" | "/dev/full" | "/dev/tty" | "/dev/stdout" | "/dev/stderr"
    )
}

/// System locations: writing there is refused in every mode.
#[must_use]
pub fn is_system(path: &Path) -> bool {
    const ROOTS: &[&str] = &[
        "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/boot", "/root",
        "/proc", "/sys", "/var", "/opt", "/srv",
    ];
    if path.starts_with("/dev") {
        return !is_benign_device(path) && !path.starts_with("/dev/shm");
    }
    ROOTS.iter().any(|root| path.starts_with(root))
}

/// Why a path is sensitive, when it is.
///
/// `extra` adds globs from the configuration; `allow` exempts globs first (a
/// checked-in `.env.example` template is not a secret).
#[must_use]
pub fn sensitivity(path: &Path, extra: &[String], allow: &[String]) -> Option<String> {
    if allow.iter().any(|pattern| glob::matches(pattern, path)) {
        return None;
    }
    if let Some(pattern) = extra.iter().find(|pattern| glob::matches(pattern, path)) {
        return Some(format!(
            "matches the configured sensitive pattern `{pattern}`"
        ));
    }
    builtin_sensitivity(path)
}

fn builtin_sensitivity(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();

    // Templates are not secrets, and denying them makes `.env` protection
    // unusable in a repository that ships one.
    if matches!(
        name.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist" | ".env.test.example"
    ) {
        return None;
    }

    // Private keys and credential stores, wherever they live.
    if name == ".env" || name.starts_with(".env.") {
        return Some("environment file".to_string());
    }
    if matches!(
        name.as_str(),
        "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | ".netrc"
            | ".pgpass"
            | ".git-credentials"
            | ".htpasswd"
            | "credentials.json"
            | "kubeconfig"
            | ".npmrc"
            | ".pypirc"
    ) {
        return Some(format!("credential file `{name}`"));
    }
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str())
        && matches!(
            extension.to_ascii_lowercase().as_str(),
            "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "tfstate"
        )
    {
        return Some(format!("`{extension}` file (private key or secret store)"));
    }
    for (directory, label) in [
        (".ssh", "SSH configuration or keys"),
        (".gnupg", "GPG keys"),
        (".aws", "AWS credentials"),
        (".azure", "Azure credentials"),
        (".docker", "Docker credentials"),
        (".kube", "Kubernetes credentials"),
        (".terraform", "Terraform state"),
    ] {
        if text.contains(&format!("/{directory}/")) || text.ends_with(&format!("/{directory}")) {
            return Some(format!("{label} directory"));
        }
    }
    if text.contains("/.config/gcloud/") {
        return Some("Google Cloud credentials".to_string());
    }
    if text.contains("/.git/hooks/") {
        return Some("git hook directory (executes on git commands)".to_string());
    }

    // System files that are sensitive on their own.
    if matches!(
        text.as_ref(),
        "/etc/shadow" | "/etc/gshadow" | "/etc/sudoers" | "/etc/passwd-"
    ) || text.starts_with("/etc/sudoers.d/")
        || (text.starts_with("/etc/ssh/") && text.ends_with("_key"))
    {
        return Some("system credential file".to_string());
    }
    None
}

/// Content shapes that mark a file as holding secrets even when its name looks
/// ordinary. Deliberately high-confidence: a false positive blocks a read.
///
/// The markers are assembled from pieces so this source file does not itself
/// look like a key store to a secret scanner (including the one that guards the
/// editor).
const SECRET_MARKERS: &[(&str, &str)] = &[
    (
        concat!("-----BEGIN ", "RSA PRIVATE KEY-----"),
        "RSA private key",
    ),
    (
        concat!("-----BEGIN ", "OPENSSH PRIVATE KEY-----"),
        "OpenSSH private key",
    ),
    (
        concat!("-----BEGIN ", "EC PRIVATE KEY-----"),
        "EC private key",
    ),
    (
        concat!("-----BEGIN ", "DSA PRIVATE KEY-----"),
        "DSA private key",
    ),
    (concat!("-----BEGIN ", "PRIVATE KEY-----"), "private key"),
    (
        concat!("-----BEGIN ", "PGP PRIVATE KEY BLOCK-----"),
        "PGP private key",
    ),
    ("AKIA", "AWS access key id"),
    ("ghp_", "GitHub token"),
    ("gho_", "GitHub token"),
    ("ghs_", "GitHub token"),
    ("ghu_", "GitHub token"),
    ("glpat-", "GitLab token"),
    ("xoxb-", "Slack token"),
    ("xoxp-", "Slack token"),
    ("sk-ant-", "Anthropic API key"),
    ("AIza", "Google API key"),
    ("npm_", "npm token"),
];

/// Largest file whose content is sniffed.
const SNIFF_BYTES: u64 = 16 * 1024;

/// Sniffs the first bytes of a regular file for a high-confidence secret shape.
///
/// Returns the kind of secret found. Files that are not regular, are larger than
/// 1 MiB, or are unreadable are not flagged here — the path rules still apply,
/// and this is only a second detector.
#[must_use]
pub fn sniff_secret(path: &Path) -> Option<&'static str> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; usize::try_from(SNIFF_BYTES).unwrap_or(16 * 1024)];
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) | Err(_) => break,
            Ok(count) => read += count,
        }
    }
    buffer.truncate(read);
    let text = String::from_utf8_lossy(&buffer);
    SECRET_MARKERS
        .iter()
        .find(|(marker, _)| text.contains(marker))
        .map(|(_, label)| *label)
}

/// Resolves a command word into the path the kernel would use.
///
/// A tilde is expanded, a relative path is joined to `cwd`, `.`/`..` are removed,
/// and the result is canonicalized when it exists. A non-existent path is
/// canonicalized through its deepest existing ancestor, so
/// `/tmp/link-to-etc/passwd` resolves to `/etc/passwd` even though the link is
/// the only existing part. There is always a race between this check and the
/// kernel's own resolution; that is what the sandbox is for, and the
/// documentation says so.
#[must_use]
pub fn resolve(word: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let expanded = match (word, home) {
        (_, None) => word.to_string(),
        ("~", Some(home)) => home.display().to_string(),
        (word, Some(home)) => match word.strip_prefix("~/") {
            Some(rest) => format!("{}/{}", home.display(), rest),
            None => word.to_string(),
        },
    };
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let normalized = normalize(&joined);
    canonical_or_ancestor(&normalized)
}

/// Lexically removes `.` and `..` without touching the filesystem.
#[must_use]
pub fn normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts
                    .last()
                    .is_some_and(|last| matches!(last, Component::Normal(_)))
                {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Canonicalizes the deepest existing ancestor and appends the rest.
fn canonical_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(parent) = existing.parent() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        existing = parent.to_path_buf();
        if let Ok(canonical) = std::fs::canonicalize(&existing) {
            let mut out = canonical;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "guardrails-paths-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos())
            ));
            std::fs::create_dir_all(&path).expect("sandbox");
            Self(path)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn locations_are_component_wise() {
        let workspace = Path::new("/work/project");
        let scratch = Path::new("/tmp/own-harness-1000/session");
        assert_eq!(
            location(Path::new("/work/project/src/main.rs"), workspace, scratch),
            Location::Workspace
        );
        assert_eq!(
            location(Path::new("/work/project-evil/x"), workspace, scratch),
            Location::Outside,
            "a sibling with a common prefix is not inside"
        );
        assert_eq!(
            location(
                Path::new("/tmp/own-harness-1000/session/x"),
                workspace,
                scratch
            ),
            Location::Scratch
        );
        assert_eq!(
            location(Path::new("/etc/hosts"), workspace, scratch),
            Location::System
        );
        assert_eq!(
            location(Path::new("/home/someone/file"), workspace, scratch),
            Location::Outside
        );
    }

    #[test]
    fn benign_devices_are_not_system_writes() {
        assert!(is_benign_device(Path::new("/dev/null")));
        assert!(!is_system(Path::new("/dev/null")));
        assert!(is_system(Path::new("/dev/sda")));
        assert!(is_system(Path::new("/etc/passwd")));
        assert!(!is_system(Path::new("/home/x/y")));
    }

    #[test]
    fn the_sensitive_floor_covers_names_directories_and_templates() {
        let none: &[String] = &[];
        let hit = |path: &str| sensitivity(Path::new(path), none, none);
        assert!(hit("/work/.env").is_some());
        assert!(hit("/work/.env.local").is_some());
        assert!(
            hit("/work/.env.example").is_none(),
            "a template is not a secret"
        );
        assert!(hit("/home/u/.ssh/id_rsa").is_some());
        assert!(hit("/home/u/.ssh/known_hosts").is_some());
        assert!(hit("/home/u/.aws/credentials").is_some());
        assert!(hit("/home/u/.config/gcloud/x").is_some());
        assert!(hit("/work/server.pem").is_some());
        assert!(hit("/work/deploy/tls.key").is_some());
        assert!(hit("/etc/shadow").is_some());
        assert!(hit("/etc/ssh/ssh_host_ed25519_key").is_some());
        assert!(hit("/work/src/main.rs").is_none());
        assert!(hit("/etc/hosts").is_none());
        assert!(hit("/work/docs/README.md").is_none());
    }

    #[test]
    fn configured_patterns_add_and_exempt() {
        let extra = vec!["/work/prod-secrets/**".to_string()];
        let allow = vec!["/work/prod-secrets/public/**".to_string()];
        assert!(sensitivity(Path::new("/work/prod-secrets/token"), &extra, &allow).is_some());
        assert!(
            sensitivity(Path::new("/work/prod-secrets/public/x"), &extra, &allow).is_none(),
            "an exempt glob wins over the extra pattern"
        );
        assert!(
            sensitivity(Path::new("/work/.env"), &extra, &allow).is_some(),
            "an exemption does not lift the floor for other paths"
        );
    }

    #[test]
    fn a_secret_under_an_innocent_name_is_sniffed() {
        let sandbox = Sandbox::new("sniff");
        let file = sandbox.0.join("config.rs");
        let marker = format!("{}{}", "-----BEGIN ", "OPENSSH PRIVATE KEY-----");
        std::fs::write(&file, format!("// nothing\n{marker}\nabc\n")).expect("write");
        assert_eq!(sniff_secret(&file), Some("OpenSSH private key"));
        let innocent = sandbox.0.join("main.rs");
        std::fs::write(&innocent, "fn main() {}\n").expect("write");
        assert_eq!(sniff_secret(&innocent), None);
    }

    #[test]
    fn dot_segments_are_removed_lexically() {
        assert_eq!(
            normalize(Path::new("/work/project/../etc/passwd")),
            Path::new("/work/etc/passwd")
        );
        assert_eq!(
            normalize(Path::new("/work/./project//x")),
            Path::new("/work/project/x")
        );
        assert_eq!(normalize(Path::new("/../../etc")), Path::new("/etc"));
    }

    #[test]
    fn a_symlink_cannot_smuggle_a_path_past_a_rule() {
        let sandbox = Sandbox::new("symlink");
        let target = sandbox.0.join("real");
        std::fs::create_dir_all(&target).expect("target");
        std::fs::write(target.join("secret"), "x").expect("write");
        let link = sandbox.0.join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let resolved = resolve(
            link.join("secret").to_str().expect("path"),
            Path::new("/"),
            None,
        );
        let expected = std::fs::canonicalize(target.join("secret")).expect("canonical");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn a_non_existent_path_resolves_through_its_existing_ancestor() {
        let sandbox = Sandbox::new("ancestor");
        let link = sandbox.0.join("link");
        std::os::unix::fs::symlink("/etc", &link).expect("symlink");
        let resolved = resolve(
            link.join("passwd-nope").to_str().expect("path"),
            Path::new("/"),
            None,
        );
        assert_eq!(resolved, Path::new("/etc/passwd-nope"));
    }

    #[test]
    fn relative_words_resolve_against_the_given_directory() {
        let resolved = resolve("src/main.rs", Path::new("/work/project"), None);
        assert_eq!(resolved, Path::new("/work/project/src/main.rs"));
        let home = Path::new("/home/u");
        assert_eq!(
            resolve("~", Path::new("/"), Some(home)),
            Path::new("/home/u")
        );
        assert_eq!(
            resolve("~/notes", Path::new("/"), Some(home)),
            Path::new("/home/u/notes")
        );
        assert_eq!(
            resolve("$HOME/x", Path::new("/"), Some(home)),
            Path::new("/$HOME/x"),
            "an unexpanded variable stays literal; the analyzer marks it unknown"
        );
    }
}

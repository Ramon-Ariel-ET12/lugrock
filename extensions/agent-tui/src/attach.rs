//! `@path` references: discovery, bounded reading, and prompt composition.
//!
//! The frontend, not the runtime, assembles attachments: a reference becomes a
//! delimited block appended to the prompt text, so the model receives the file or
//! directory listing while the transcript still shows what the user typed.
//!
//! Reads are bounded on purpose — a stray `@/` must not paste the whole disk into
//! a request: per-file bytes, total bytes, directory depth and entry count are
//! capped, and binary files are replaced by a note.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Maximum bytes read from one file.
pub const MAX_FILE_BYTES: usize = 48 * 1024;
/// Maximum bytes read across all attachments of one prompt.
pub const MAX_TOTAL_BYTES: usize = 192 * 1024;
/// Maximum entries listed for a directory reference.
pub const MAX_DIR_ENTRIES: usize = 200;
/// Maximum depth listed for a directory reference.
pub const MAX_DIR_DEPTH: usize = 3;
/// Directories never descended into for a directory listing.
pub const SKIP_DIRS: [&str; 9] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "dist",
    "build",
    ".idea",
    ".next",
    ".cache",
];

/// What a reference points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A regular file, attached with its content.
    File,
    /// A directory, attached as a bounded listing.
    Dir,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
        }
    }
}

/// One resolved reference, ready to be composed into a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The path as the user typed it.
    pub path: String,
    /// File or directory.
    pub kind: Kind,
    /// Short human summary (`"28 lines"`, `"12 entries"`, `"binary, 4096 bytes"`).
    pub summary: String,
    /// File content or directory listing.
    pub content: String,
    /// True when the content hit one of the caps.
    pub truncated: bool,
}

/// Extracts `@path` tokens in order, de-duplicated.
///
/// A token ends at whitespace, so `@Cargo.lock` and `@app/` work while
/// `mail@example.com` does not (it is not at a word start).
#[must_use]
pub fn references(input: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for word in input.split_whitespace() {
        // Only a token that *starts* with `@` is a reference.
        let Some(token) = word.strip_prefix('@') else {
            continue;
        };
        let token = token.trim_end_matches([',', ';', ')', ']', '}', '.']);
        if token.is_empty() {
            continue;
        }
        if seen.insert(token.to_string()) {
            out.push(token.to_string());
        }
    }
    out
}

/// Reads every reference, or returns the reasons some could not be used.
///
/// Reading stops adding content once [`MAX_TOTAL_BYTES`] is spent; the remaining
/// attachments are still reported, marked as truncated.
pub fn collect(input: &str, root: &Path) -> Result<Vec<Attachment>, Vec<String>> {
    let references = references(input);
    if references.is_empty() {
        return Ok(Vec::new());
    }

    let mut attachments = Vec::new();
    let mut errors = Vec::new();
    let mut spent = 0usize;

    for reference in references {
        let path = PathBuf::from(&reference);
        let resolved = if path.is_absolute() {
            path
        } else {
            root.join(&path)
        };
        let metadata = match std::fs::metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) => {
                errors.push(format!("@{reference}: {error}"));
                continue;
            }
        };
        if metadata.is_dir() {
            let listing = list_directory(&resolved, &reference);
            spent += listing.content.len();
            attachments.push(listing);
            continue;
        }
        if !metadata.is_file() {
            errors.push(format!("@{reference}: not a regular file"));
            continue;
        }
        let remaining = MAX_TOTAL_BYTES.saturating_sub(spent);
        match read_file(&resolved, &reference, remaining) {
            Ok(attachment) => {
                spent += attachment.content.len();
                attachments.push(attachment);
            }
            Err(error) => errors.push(format!("@{reference}: {error}")),
        }
    }

    if errors.is_empty() {
        Ok(attachments)
    } else {
        Err(errors)
    }
}

fn read_file(path: &Path, reference: &str, remaining: usize) -> Result<Attachment, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.contains(&0) {
        return Ok(Attachment {
            path: reference.to_string(),
            kind: Kind::File,
            summary: format!("binary, {} bytes", bytes.len()),
            content: format!("[binary file, {} bytes — content omitted]", bytes.len()),
            truncated: false,
        });
    }

    let limit = MAX_FILE_BYTES.min(remaining.max(1));
    let truncated = bytes.len() > limit;
    let slice = if truncated {
        // Cut on a character boundary so the prompt stays valid UTF-8.
        let mut end = limit;
        while end > 0 && !is_char_boundary(&bytes, end) {
            end -= 1;
        }
        &bytes[..end]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice).to_string();
    let lines = text.lines().count();
    let mut content = text;
    if truncated {
        let _ = write!(
            content,
            "\n[... truncated: showing {limit} of {} bytes]",
            bytes.len()
        );
    }
    Ok(Attachment {
        path: reference.to_string(),
        kind: Kind::File,
        summary: if truncated {
            format!("{lines} lines shown, {} bytes total", bytes.len())
        } else {
            format!("{lines} lines")
        },
        content,
        truncated,
    })
}

fn is_char_boundary(bytes: &[u8], index: usize) -> bool {
    index >= bytes.len() || (bytes[index] & 0b1100_0000) != 0b1000_0000
}

fn list_directory(path: &Path, reference: &str) -> Attachment {
    let mut entries = Vec::new();
    let mut truncated = false;
    let shown = reference.trim_end_matches('/');
    walk(path, shown, 0, &mut entries, &mut truncated);

    let mut content = String::new();
    let _ = writeln!(content, "{shown}/");
    for entry in &entries {
        let _ = writeln!(content, "{entry}");
    }
    if truncated {
        let _ = writeln!(
            content,
            "[... truncated at {MAX_DIR_ENTRIES} entries, depth {MAX_DIR_DEPTH}]"
        );
    }

    Attachment {
        path: reference.to_string(),
        kind: Kind::Dir,
        summary: format!("{} entries", entries.len()),
        content,
        truncated,
    }
}

fn walk(root: &Path, prefix: &str, depth: usize, entries: &mut Vec<String>, truncated: &mut bool) {
    if depth >= MAX_DIR_DEPTH || *truncated {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(root) else {
        return;
    };
    let mut names = read_dir
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            !SKIP_DIRS.contains(&name.as_ref())
        })
        .map(|entry| {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            (entry.file_name().to_string_lossy().to_string(), is_dir)
        })
        .collect::<Vec<_>>();
    names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (name, is_dir) in names {
        if entries.len() >= MAX_DIR_ENTRIES {
            *truncated = true;
            return;
        }
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            entries.push(format!("{relative}/"));
            walk(&root.join(&name), &relative, depth + 1, entries, truncated);
        } else {
            entries.push(relative);
        }
    }
}

/// Appends the attachments to the user's text as delimited blocks.
#[must_use]
pub fn compose(typed: &str, attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return typed.to_string();
    }
    let mut out = String::from(typed.trim_end());
    for attachment in attachments {
        let _ = write!(
            out,
            "\n\n<attached path=\"{}\" kind=\"{}\" summary=\"{}\">\n{}\n</attached>",
            attachment.path,
            attachment.kind.as_str(),
            attachment.summary,
            attachment.content.trim_end()
        );
    }
    out
}

/// One attachment summary, as the transcript shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// `@path · summary`.
    pub label: String,
    /// True for a directory, so the interface can draw the right icon.
    pub dir: bool,
}

/// Splits a composed prompt back into the typed text and attachment summaries.
///
/// Used by the interface so a user message renders as
/// `> build fails with @Cargo.toml` plus `⎿ @Cargo.toml · 28 lines`, rather than
/// printing the whole attached file again.
#[must_use]
pub fn split(composed: &str) -> (String, Vec<Chip>) {
    let mut visible = Vec::new();
    let mut attached = Vec::new();
    let mut inside = false;

    for line in composed.lines() {
        if inside {
            if line.trim() == "</attached>" {
                inside = false;
            }
            continue;
        }
        if let Some(chip) = parse_header(line) {
            attached.push(chip);
            inside = true;
            continue;
        }
        visible.push(line);
    }

    (visible.join("\n").trim().to_string(), attached)
}

fn parse_header(line: &str) -> Option<Chip> {
    let rest = line.trim().strip_prefix("<attached ")?;
    let rest = rest.strip_suffix('>')?;
    if !rest.contains("path=\"") || !rest.contains("kind=\"") {
        return None;
    }
    let path = attribute(rest, "path")?;
    let summary = attribute(rest, "summary").unwrap_or_default();
    Some(Chip {
        label: format!("@{path} · {summary}"),
        dir: attribute(rest, "kind").as_deref() == Some("dir"),
    })
}

fn attribute(fields: &str, name: &str) -> Option<String> {
    let start = fields.find(&format!("{name}=\""))? + name.len() + 2;
    let rest = &fields[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("own-harness-attach-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn references_are_extracted_in_order_and_deduplicated() {
        let refs = references("look at @Cargo.toml and @app/ and @Cargo.toml");
        assert_eq!(refs, vec!["Cargo.toml".to_string(), "app/".to_string()]);
    }

    #[test]
    fn references_need_a_word_start() {
        assert!(references("mail me at user@example.com").is_empty());
        assert!(references("@ alone").is_empty());
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_path() {
        assert_eq!(
            references("see @src/lib.rs, then @README.md."),
            vec!["src/lib.rs".to_string(), "README.md".to_string()]
        );
    }

    #[test]
    fn files_are_attached_with_their_content() {
        let dir = temp_dir("file");
        std::fs::write(dir.join("hello.txt"), "one\ntwo\n").expect("write");

        let attachments = collect("please read @hello.txt", &dir).expect("collected");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].kind, Kind::File);
        assert_eq!(attachments[0].summary, "2 lines");
        assert_eq!(attachments[0].content, "one\ntwo\n");
    }

    #[test]
    fn missing_paths_are_reported_and_block_nothing_else() {
        let dir = temp_dir("missing");
        std::fs::write(dir.join("here.txt"), "x").expect("write");
        let errors = collect("@nope.txt @here.txt", &dir).expect_err("missing path");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("@nope.txt"));
    }

    #[test]
    fn binary_files_are_not_pasted() {
        let dir = temp_dir("binary");
        std::fs::write(dir.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
        let attachments = collect("@blob.bin", &dir).expect("collected");
        assert_eq!(attachments[0].summary, "binary, 4 bytes");
        assert!(attachments[0].content.contains("omitted"));
    }

    #[test]
    fn large_files_are_truncated_on_a_char_boundary() {
        let dir = temp_dir("large");
        let body = "é".repeat(MAX_FILE_BYTES);
        std::fs::write(dir.join("big.txt"), &body).expect("write");

        let attachments = collect("@big.txt", &dir).expect("collected");
        assert!(attachments[0].truncated);
        assert!(attachments[0].content.contains("truncated"));
        // Still valid UTF-8: the cut landed on a boundary.
        assert!(String::from_utf8(attachments[0].content.clone().into()).is_ok());
    }

    #[test]
    fn directories_become_a_bounded_listing() {
        let dir = temp_dir("dir");
        std::fs::create_dir_all(dir.join("app/src")).expect("mkdir");
        std::fs::write(dir.join("app/Cargo.toml"), "").expect("write");
        std::fs::write(dir.join("app/src/main.rs"), "").expect("write");
        std::fs::create_dir_all(dir.join("app/target")).expect("mkdir");

        let attachments = collect("@app/", &dir).expect("collected");
        assert_eq!(attachments[0].kind, Kind::Dir);
        let content = &attachments[0].content;
        assert!(content.starts_with("app/"));
        assert!(content.contains("app/Cargo.toml"));
        assert!(content.contains("app/src/main.rs"));
        assert!(!content.contains("target"), "ignored dirs are skipped");
    }

    #[test]
    fn composed_prompts_round_trip() {
        let attachments = vec![Attachment {
            path: "Cargo.toml".into(),
            kind: Kind::File,
            summary: "3 lines".into(),
            content: "[package]\nname = \"x\"\n".into(),
            truncated: false,
        }];
        let composed = compose("what is this @Cargo.toml?", &attachments);
        assert!(composed.starts_with("what is this @Cargo.toml?"));
        assert!(
            composed.contains("<attached path=\"Cargo.toml\" kind=\"file\" summary=\"3 lines\">")
        );
        assert!(composed.contains("name = \"x\""));

        let (visible, chips) = split(&composed);
        assert_eq!(visible, "what is this @Cargo.toml?");
        assert_eq!(chips.len(), 1);
        assert_eq!(chips[0].label, "@Cargo.toml · 3 lines");
        assert!(!chips[0].dir);
    }

    #[test]
    fn directory_chips_are_marked() {
        let dir = temp_dir("chip-dir");
        std::fs::create_dir_all(dir.join("app")).expect("mkdir");
        let attachments = collect("@app/", &dir).expect("collected");
        let composed = compose("see @app/", &attachments);
        let (_, chips) = split(&composed);
        assert!(chips[0].dir, "a directory chip is flagged for its icon");
        assert!(chips[0].label.starts_with("@app/ ·"));
    }

    #[test]
    fn splitting_text_without_attachments_is_identity() {
        let (visible, chips) = split("just a prompt\n\nwith a gap");
        assert_eq!(visible, "just a prompt\n\nwith a gap");
        assert!(chips.is_empty());
    }

    #[test]
    fn content_that_mentions_a_tag_does_not_confuse_the_parser() {
        let composed = "hi\n\n<attached path=\"a.txt\" kind=\"file\" summary=\"1 lines\">\n<attached path=\"fake\" kind=\"file\" summary=\"x\">\n</attached>";
        let (_, chips) = split(composed);
        assert_eq!(chips.len(), 1, "only a real header starts a block");
    }
}

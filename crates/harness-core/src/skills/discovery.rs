//! Filesystem discovery: turn skill roots into validated descriptors.
//!
//! Discovery reads only what identifies a package (`SKILL.md` and the file names
//! around it), never the resource contents, so indexing a large tree costs one
//! metadata pass. Instructions are read when a skill is activated.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_api::{
    InlineSkill, SKILL_FILE, SkillDescriptor, SkillError, SkillMetadata, SkillName, SkillProvider,
    SkillResources, SkillRoot, SkillSource,
};
use serde_json::Value;

use super::frontmatter;

/// Largest `SKILL.md` accepted, in bytes.
pub const MAX_INSTRUCTIONS_BYTES: u64 = 512 * 1024;

/// Largest number of resource files indexed per package.
pub const MAX_RESOURCES: usize = 200;

/// Depth below the skill root that discovery walks.
const MAX_DEPTH: usize = 4;

/// Directories that belong to a package rather than to its `other` files.
const RESOURCE_DIRS: [&str; 5] = ["scripts", "references", "assets", "examples", "agents"];

/// Result of one discovery pass.
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    /// Skills, sorted by name, after precedence.
    pub skills: Vec<SkillDescriptor>,
    /// Problems that did not stop discovery.
    pub diagnostics: Vec<String>,
}

impl Discovery {
    /// Number of packages that lost a name clash to another source.
    #[must_use]
    pub fn shadowed_count(&self) -> usize {
        self.skills.iter().map(|skill| skill.shadowed.len()).sum()
    }
}

/// Scans every root and reads every inline skill.
///
/// Duplicate names resolve by [`SkillSource::rank`] first and by root order
/// second, so the result does not depend on directory iteration order. A losing
/// package is recorded on the winner (`shadowed`) instead of vanishing.
#[must_use]
pub fn discover(roots: &[SkillRoot], providers: &[Arc<dyn SkillProvider>]) -> Discovery {
    let mut discovery = Discovery::default();
    let mut candidates: Vec<(usize, SkillDescriptor)> = Vec::new();

    for (order, root) in roots.iter().enumerate() {
        let path = &root.path;
        if !path.is_dir() {
            if root.required {
                discovery.diagnostics.push(format!(
                    "required skill root is not a directory: {}",
                    path.display()
                ));
            }
            continue;
        }
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                discovery.diagnostics.push(format!(
                    "skill root {} could not be read: {error}",
                    path.display()
                ));
                continue;
            }
        };
        let mut directories: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|entry| entry.is_dir())
            .collect();
        directories.sort();

        for directory in directories {
            match read_package(&directory, &root.source) {
                Ok(descriptor) => {
                    for diagnostic in &descriptor.diagnostics {
                        discovery
                            .diagnostics
                            .push(format!("{}: {diagnostic}", descriptor.name()));
                    }
                    candidates.push((order, descriptor));
                }
                Err(Skip::Missing) => {}
                Err(Skip::Rejected { name, reason }) => {
                    discovery.diagnostics.push(format!("{name}: {reason}"));
                }
            }
        }
    }

    for provider in providers {
        let id = provider.id();
        let source = SkillSource::Extension { id: id.clone() };
        for root in provider.roots(&source) {
            let mut roots = vec![root];
            // Extension roots are attributed to the extension even when the
            // provider built the root with another source.
            for root in &mut roots {
                root.source = source.clone();
            }
            let nested = discover(&roots, &[]);
            discovery.diagnostics.extend(nested.diagnostics);
            for descriptor in nested.skills {
                candidates.push((usize::MAX, descriptor));
            }
        }
        for inline in provider.skills() {
            let order = usize::MAX;
            candidates.push((order, inline_descriptor(inline, &id)));
        }
    }

    // Keep the best candidate per name: highest source rank (the more specific
    // level wins), and among equals the earliest root. A rank is not ordered
    // like a root index — a project skill outranks a user one even when the user
    // directory was scanned first — so the comparison is spelled out.
    let mut best: BTreeMap<SkillName, (u8, usize, SkillDescriptor)> = BTreeMap::new();
    for (order, descriptor) in candidates {
        let rank = descriptor.source.rank();
        let name = descriptor.name().clone();
        match best.get_mut(&name) {
            None => {
                best.insert(name, (rank, order, descriptor));
            }
            Some((existing_rank, existing_order, winner)) => {
                let new_wins =
                    rank > *existing_rank || (rank == *existing_rank && order < *existing_order);
                if new_wins {
                    // The previous winner becomes a shadowed source, and its own
                    // shadow list follows: three copies of one name must still
                    // all be visible on the surviving descriptor.
                    let mut replacement = descriptor;
                    replacement.shadowed.push(winner.source.clone());
                    replacement.shadowed.extend(winner.shadowed.iter().cloned());
                    replacement.diagnostics.push(format!(
                        "shadowed a {} package with the same name",
                        winner.source
                    ));
                    replacement
                        .diagnostics
                        .extend(winner.diagnostics.iter().cloned());
                    *existing_rank = rank;
                    *existing_order = order;
                    *winner = replacement;
                } else {
                    winner.shadowed.push(descriptor.source.clone());
                    winner.diagnostics.push(format!(
                        "shadowed a {} package with the same name",
                        descriptor.source
                    ));
                }
            }
        }
    }
    discovery.skills = best.into_values().map(|(_, _, skill)| skill).collect();
    discovery
        .skills
        .sort_by(|a, b| a.name().as_str().cmp(b.name().as_str()));
    discovery
}

/// Why a directory was not read as a package.
enum Skip {
    /// The directory holds no `SKILL.md`, which is not an error.
    Missing,
    /// The package exists but is unusable.
    Rejected { name: String, reason: String },
}

/// Reads one package directory into a descriptor.
fn read_package(directory: &Path, source: &SkillSource) -> Result<SkillDescriptor, Skip> {
    let entry = directory.join(SKILL_FILE);
    let name = directory
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().to_string());
    let Ok(metadata) = std::fs::metadata(&entry) else {
        return Err(Skip::Missing);
    };
    if !metadata.is_file() {
        return Err(Skip::Rejected {
            name,
            reason: format!("{} is not a file", entry.display()),
        });
    }
    if metadata.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(Skip::Rejected {
            name,
            reason: format!(
                "{SKILL_FILE} is {} bytes, over the {MAX_INSTRUCTIONS_BYTES} byte limit",
                metadata.len()
            ),
        });
    }
    let text = std::fs::read_to_string(&entry).map_err(|error| Skip::Rejected {
        name: name.clone(),
        reason: format!("{SKILL_FILE} could not be read: {error}"),
    })?;

    let mut diagnostics = Vec::new();
    let (mut metadata, body_bytes) =
        match frontmatter::parse(&text) {
            Ok(parsed) => {
                let body_bytes = u64::try_from(parsed.body.len()).unwrap_or(u64::MAX);
                let metadata = metadata_from_fields(&parsed.fields, &name, &mut diagnostics)
                    .map_err(|error| Skip::Rejected {
                        name: name.clone(),
                        reason: error.to_string(),
                    })?;
                (metadata, body_bytes)
            }
            Err(error) => {
                return Err(Skip::Rejected {
                    name,
                    reason: error.to_string(),
                });
            }
        };
    if metadata.name.as_str() != name {
        diagnostics.push(format!(
            "directory is `{name}` but the frontmatter says `{}`; using the frontmatter name",
            metadata.name
        ));
    }
    let mut resources = SkillResources::default();
    index_resources(directory, &mut resources, &mut diagnostics);
    metadata.description = metadata.description.trim().to_string();

    Ok(SkillDescriptor {
        metadata,
        source: source.clone(),
        root: Some(directory.to_path_buf()),
        entry: Some(entry),
        instructions_bytes: body_bytes,
        resources,
        diagnostics,
        shadowed: Vec::new(),
    })
}

/// Turns frontmatter fields into typed metadata, preserving unknown keys.
pub fn metadata_from_fields(
    fields: &BTreeMap<String, Value>,
    directory_name: &str,
    diagnostics: &mut Vec<String>,
) -> Result<SkillMetadata, SkillError> {
    let name_text = fields
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(directory_name);
    let name = SkillName::new(name_text).map_err(|error| SkillError::InvalidPackage {
        name: directory_name.to_string(),
        reason: error.to_string(),
    })?;

    let description = fields.get("description").map(text_of).unwrap_or_default();
    if description.trim().is_empty() {
        diagnostics.push("no `description`; the model cannot decide when to use it".to_string());
    }

    let mut metadata = SkillMetadata::new(name, description);
    metadata.license = string_field(fields, "license");
    metadata.compatibility = string_field(fields, "compatibility");
    metadata.version = string_field(fields, "version");
    metadata.argument_hint = string_field(fields, "argument-hint");
    metadata.allowed_tools = list_field(fields, "allowed-tools")
        .into_iter()
        .map(|entry| normalize_tool_spec(&entry))
        .filter(|entry| !entry.is_empty())
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    metadata
        .allowed_tools
        .retain(|tool| seen.insert(tool.clone()));
    if let Some(value) = bool_field(
        fields,
        &["disable-model-invocation", "disable_model_invocation"],
    ) {
        metadata.disable_model_invocation = value;
    }
    if let Some(value) = bool_field(fields, &["user-invocable", "user_invocable"]) {
        metadata.user_invocable = value;
    }
    if let Some(Value::Object(map)) = fields.get("metadata") {
        metadata.metadata = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    } else if fields.contains_key("metadata") {
        diagnostics.push("`metadata` is not a mapping; ignored".to_string());
    }

    let known = [
        "name",
        "description",
        "license",
        "compatibility",
        "metadata",
        "allowed-tools",
        "allowed_tools",
        "user-invocable",
        "user_invocable",
        "disable-model-invocation",
        "disable_model_invocation",
        "argument-hint",
        "version",
    ];
    for (key, value) in fields {
        if !known.contains(&key.as_str()) {
            metadata.extra.insert(key.clone(), value.clone());
        }
    }
    Ok(metadata)
}

fn inline_descriptor(inline: InlineSkill, extension_id: &str) -> SkillDescriptor {
    let resources = SkillResources {
        bytes: inline
            .resources
            .iter()
            .map(|(path, content)| {
                let bytes = path.len().saturating_add(content.len());
                u64::try_from(bytes).unwrap_or(u64::MAX)
            })
            .sum(),
        other: inline.resources.keys().cloned().collect(),
        ..SkillResources::default()
    };
    SkillDescriptor {
        metadata: inline.metadata,
        source: SkillSource::Inline {
            id: extension_id.to_string(),
        },
        root: None,
        entry: None,
        instructions_bytes: u64::try_from(inline.instructions.len()).unwrap_or(u64::MAX),
        resources,
        diagnostics: Vec::new(),
        shadowed: Vec::new(),
    }
}

/// Reduces a declared tool to the name this harness calls it by.
///
/// Claude Code writes `Bash(npx:*)` and a bare `read`; both mean "this tool".
/// The pattern is advisory and the permission system still decides, so only the
/// name is kept, lowercased to match the tool registry.
fn normalize_tool_spec(spec: &str) -> String {
    let name = spec.split('(').next().unwrap_or(spec).trim();
    name.to_ascii_lowercase()
}

fn string_field(fields: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn bool_field(fields: &BTreeMap<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| {
        fields.get(*key).and_then(|value| match value {
            Value::Bool(value) => Some(*value),
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Some(true),
                "false" | "no" | "off" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        })
    })
}

fn list_field(fields: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    let alt = key.replace('-', "_");
    let value = fields.get(key).or_else(|| fields.get(&alt));
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::trim))
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect(),
        Some(Value::String(text)) => split_specs(text),
        _ => Vec::new(),
    }
}

/// Splits a `allowed-tools` text value into entries.
///
/// Entries are separated by commas or whitespace, but a permission spec such as
/// `Bash(npx --no-install playwright:*)` contains both, so a parenthesised group
/// is kept whole.
fn split_specs(text: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' | ' ' | '\t' if depth == 0 => {
                if !current.trim().is_empty() {
                    entries.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        entries.push(current.trim().to_string());
    }
    entries
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    }
}

fn index_resources(
    directory: &Path,
    resources: &mut SkillResources,
    diagnostics: &mut Vec<String>,
) {
    let root = directory;
    let mut bytes: u64 = 0;

    for name in RESOURCE_DIRS {
        let dir = root.join(name);
        if !dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk(&dir, root, 1, &mut files, &mut bytes, diagnostics);
        files.sort();
        match name {
            "scripts" => resources.scripts = files,
            "references" => resources.references = files,
            "assets" => resources.assets = files,
            "examples" => resources.examples = files,
            _ => resources.agents = files,
        }
    }

    let mut other = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            if name == SKILL_FILE || name.starts_with('.') {
                continue;
            }
            bytes =
                bytes.saturating_add(std::fs::metadata(&path).map_or(0, |metadata| metadata.len()));
            other.push(name);
        }
    }
    other.sort();
    resources.other = other;
    resources.bytes = bytes;
}

fn walk(
    dir: &Path,
    root: &Path,
    depth: usize,
    files: &mut Vec<String>,
    bytes: &mut u64,
    diagnostics: &mut Vec<String>,
) {
    if depth > MAX_DEPTH {
        diagnostics.push(format!(
            "{} is deeper than {MAX_DEPTH} levels; not indexed",
            dir.strip_prefix(root).unwrap_or(dir).display()
        ));
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string());
        let Some(name) = name else { continue };
        if name.starts_with('.') {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            diagnostics.push(format!(
                "{} is a symlink; not indexed",
                path.strip_prefix(root).unwrap_or(&path).display()
            ));
            continue;
        }
        if metadata.is_dir() {
            walk(&path, root, depth + 1, files, bytes, diagnostics);
            continue;
        }
        if files.len() >= MAX_RESOURCES {
            diagnostics.push(format!(
                "more than {MAX_RESOURCES} resources; the rest is skipped"
            ));
            return;
        }
        *bytes = bytes.saturating_add(metadata.len());
        if let Ok(relative) = path.strip_prefix(root) {
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, relative: &str, content: &str) {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(path, content).expect("write file");
    }

    struct Temp {
        root: PathBuf,
    }

    impl Temp {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("harness-skills-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("temp dir");
            Self { root }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn skill(dir: &Path, name: &str, description: &str) {
        write(
            dir,
            &format!("{name}/{SKILL_FILE}"),
            &format!("---\nname: {name}\ndescription: {description}\n---\nBody of {name}.\n"),
        );
    }

    #[test]
    fn packages_are_indexed_with_their_resources() {
        let temp = Temp::new("index");
        let root = temp.root.join("skills");
        skill(&root, "pdf", "Read PDFs");
        write(&root, "pdf/scripts/run.sh", "#!/bin/sh\n");
        write(&root, "pdf/references/guide.md", "# guide");
        write(&root, "pdf/assets/logo.png", "png");
        write(&root, "pdf/extra.txt", "extra");
        let discovery = discover(&[SkillRoot::new(&root, SkillSource::Project)], &[]);
        assert_eq!(discovery.skills.len(), 1);
        let skill = &discovery.skills[0];
        assert_eq!(skill.name().as_str(), "pdf");
        assert_eq!(skill.resources.scripts, vec!["scripts/run.sh"]);
        assert_eq!(skill.resources.references, vec!["references/guide.md"]);
        assert_eq!(skill.resources.assets, vec!["assets/logo.png"]);
        assert_eq!(skill.resources.other, vec!["extra.txt"]);
        assert!(skill.resources.bytes > 0);
        assert!(skill.instructions_bytes > 0);
    }

    #[test]
    fn a_directory_without_skill_file_is_not_an_error() {
        let temp = Temp::new("missing");
        let root = temp.root.join("skills");
        std::fs::create_dir_all(root.join("not-a-skill")).expect("dir");
        let discovery = discover(&[SkillRoot::new(&root, SkillSource::Project)], &[]);
        assert!(discovery.skills.is_empty());
        assert!(discovery.diagnostics.is_empty());
    }

    #[test]
    fn a_broken_package_is_reported_and_skipped() {
        let temp = Temp::new("broken");
        let root = temp.root.join("skills");
        write(&root, "bad/SKILL.md", "no frontmatter");
        skill(&root, "good", "fine");
        let discovery = discover(&[SkillRoot::new(&root, SkillSource::Project)], &[]);
        assert_eq!(discovery.skills.len(), 1);
        assert_eq!(discovery.skills[0].name().as_str(), "good");
        assert!(
            discovery
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.contains("bad")),
            "{:?}",
            discovery.diagnostics
        );
    }

    #[test]
    fn project_wins_a_name_clash_and_the_loser_is_recorded() {
        let temp = Temp::new("clash");
        let user = temp.root.join("user");
        let project = temp.root.join("project");
        skill(&user, "shared", "from the user");
        skill(&project, "shared", "from the project");
        let discovery = discover(
            &[
                SkillRoot::new(&user, SkillSource::User),
                SkillRoot::new(&project, SkillSource::Project),
            ],
            &[],
        );
        assert_eq!(discovery.skills.len(), 1);
        let winner = &discovery.skills[0];
        assert_eq!(winner.description(), "from the project");
        assert_eq!(winner.shadowed, vec![SkillSource::User]);
        assert_eq!(discovery.shadowed_count(), 1);
    }

    #[test]
    fn the_earlier_root_wins_within_one_level() {
        let temp = Temp::new("same-level");
        let first = temp.root.join("first");
        let second = temp.root.join("second");
        skill(&first, "shared", "from the first root");
        skill(&second, "shared", "from the second root");
        let discovery = discover(
            &[
                SkillRoot::new(&first, SkillSource::User),
                SkillRoot::new(&second, SkillSource::User),
            ],
            &[],
        );
        assert_eq!(discovery.skills.len(), 1);
        assert_eq!(discovery.skills[0].description(), "from the first root");
        assert_eq!(discovery.skills[0].shadowed, vec![SkillSource::User]);
    }

    #[test]
    fn permission_style_tool_specs_are_split_whole() {
        let temp = Temp::new("specs");
        let root = temp.root.join("skills");
        write(
            &root,
            "browser/SKILL.md",
            "---\nname: browser\ndescription: d\nallowed-tools: Bash(playwright-cli:*) Bash(npx --no-install playwright:*) read\n---\nbody",
        );
        let discovery = discover(&[SkillRoot::new(&root, SkillSource::Project)], &[]);
        assert_eq!(
            discovery.skills[0].metadata.allowed_tools,
            vec!["bash", "read"],
            "a parenthesised group is one entry, reduced to its tool name, and names are unique"
        );
    }

    #[test]
    fn a_missing_required_root_is_reported_but_an_optional_one_is_not() {
        let temp = Temp::new("required");
        let missing = temp.root.join("nope");
        let optional = discover(&[SkillRoot::new(&missing, SkillSource::User)], &[]);
        assert!(optional.diagnostics.is_empty());
        let required = discover(
            &[SkillRoot::new(&missing, SkillSource::User).required(true)],
            &[],
        );
        assert_eq!(required.diagnostics.len(), 1);
        assert!(required.diagnostics[0].contains("required skill root"));
    }

    #[test]
    fn unknown_metadata_is_preserved() {
        let temp = Temp::new("extra");
        let root = temp.root.join("skills");
        write(
            &root,
            "vendor/SKILL.md",
            "---\nname: vendor\ndescription: d\nx-vendor:\n  team: infra\nallowed_tools: bash, read\n---\nbody",
        );
        let discovery = discover(&[SkillRoot::new(&root, SkillSource::Project)], &[]);
        let metadata = &discovery.skills[0].metadata;
        assert_eq!(
            metadata.extra.get("x-vendor"),
            Some(&serde_json::json!({"team": "infra"}))
        );
        assert_eq!(metadata.allowed_tools, vec!["bash", "read"]);
        assert_eq!(normalize_tool_spec("Bash(npx:*)"), "bash");
        assert_eq!(normalize_tool_spec("Grep"), "grep");
    }
}

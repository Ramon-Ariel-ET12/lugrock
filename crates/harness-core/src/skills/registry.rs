//! The skill index: discovery results, activation state and resource access.
//!
//! Discovery is metadata-only. Activating a skill reads its `SKILL.md` body,
//! renders the invocation arguments into it and records the activation; the
//! instructions then travel to the model through whatever channel the caller
//! uses (a tool result, or a prompt the frontend submits). Resources are read on
//! demand and never indexed into the context.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::api::{
    DEFAULT_MAX_INSTRUCTIONS, InlineSkill, SKILL_FILE, SkillActivation, SkillActivationState,
    SkillArguments, SkillDescriptor, SkillError, SkillEvent, SkillEventKind, SkillName,
    SkillProvider, SkillResource, SkillResources, SkillRoot, SkillSource, SkillState,
};

use super::discovery::{self, MAX_INSTRUCTIONS_BYTES};
use super::frontmatter;
use crate::events::bus::EventBus;

/// Who is activating a skill; the two invocation flags are checked per caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillCaller {
    /// The user typed `/skill:<name>`.
    User,
    /// The model called the `skill` tool.
    Model,
}

/// Budgets and switches of the skill subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillConfig {
    /// Characters of one skill's instructions that may enter the context.
    pub max_instructions_chars: usize,
    /// Bytes of one resource file that may be read.
    pub max_resource_bytes: u64,
    /// Characters of instructions all active skills may hold at once.
    pub max_active_chars: usize,
    /// Whether a skill's `allowed-tools` restricts the tools the model may call
    /// while it is the most recently activated skill.
    pub enforce_allowed_tools: bool,
}

impl Default for SkillConfig {
    fn default() -> Self {
        Self {
            max_instructions_chars: DEFAULT_MAX_INSTRUCTIONS,
            max_resource_bytes: 256 * 1024,
            max_active_chars: 96 * 1024,
            enforce_allowed_tools: false,
        }
    }
}

struct Entry {
    descriptor: SkillDescriptor,
    inline: Option<InlineSkill>,
}

#[derive(Default)]
struct Index {
    skills: BTreeMap<SkillName, Entry>,
    activations: BTreeMap<SkillName, SkillActivationState>,
    sequence: u64,
    diagnostics: Vec<String>,
}

/// The skill subsystem of one harness.
pub struct SkillRuntime {
    roots: Vec<SkillRoot>,
    providers: RwLock<Vec<Arc<dyn SkillProvider>>>,
    config: SkillConfig,
    index: RwLock<Index>,
    bus: Arc<EventBus>,
}

impl std::fmt::Debug for SkillRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillRuntime")
            .field("roots", &self.roots.len())
            .field("providers", &self.providers().len())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SkillRuntime {
    /// Creates a runtime. Call [`SkillRuntime::discover`] to fill the index.
    #[must_use]
    pub fn new(
        roots: Vec<SkillRoot>,
        providers: Vec<Arc<dyn SkillProvider>>,
        config: SkillConfig,
        bus: Arc<EventBus>,
    ) -> Arc<Self> {
        Arc::new(Self {
            roots,
            providers: RwLock::new(providers),
            config,
            index: RwLock::new(Index::default()),
            bus,
        })
    }

    /// Re-scans every root and provider.
    ///
    /// Activations of skills that are still discoverable survive; activations of
    /// skills that disappeared are dropped, so an interface never shows an
    /// active skill the model can no longer read.
    pub async fn discover(self: &Arc<Self>) -> Vec<SkillState> {
        let previous = self.lock().skills.keys().cloned().collect::<Vec<_>>();
        let providers = self.providers();
        let discovery = discovery::discover(&self.roots, &providers);

        let mut fresh: BTreeMap<SkillName, Entry> = BTreeMap::new();
        for descriptor in discovery.skills.clone() {
            let inline = providers
                .iter()
                .flat_map(|provider| provider.skills())
                .find(|skill| skill.metadata.name == *descriptor.name());
            fresh.insert(descriptor.name().clone(), Entry { descriptor, inline });
        }

        let mut dropped = Vec::new();
        {
            let mut index = self.lock_write();
            index.skills = fresh;
            index.diagnostics.clone_from(&discovery.diagnostics);
            let alive_names: Vec<SkillName> = index.skills.keys().cloned().collect();
            index.activations.retain(|name, _| {
                let alive = alive_names.contains(name);
                if !alive {
                    dropped.push(name.clone());
                }
                alive
            });
        }

        let states = self.list();
        if states.is_empty() && previous.is_empty() && dropped.is_empty() {
            // Nothing discovered and nothing lost: a harness without skills must
            // not put lifecycle noise on the bus.
            return states;
        }
        let known: Vec<SkillName> = states.iter().map(|state| state.name.clone()).collect();
        let added: Vec<SkillName> = known
            .iter()
            .filter(|name| !previous.contains(*name))
            .cloned()
            .collect();
        for name in &added {
            let source = states
                .iter()
                .find(|state| state.name == *name)
                .map(|state| state.source.label());
            let event = SkillEvent::new(name.as_str(), SkillEventKind::Discovered);
            self.emit(source.map_or(event.clone(), |source| event.with_source(source)))
                .await;
        }
        for name in &dropped {
            self.emit(
                SkillEvent::new(name.as_str(), SkillEventKind::Failed)
                    .with_detail("no longer discoverable; activation dropped"),
            )
            .await;
        }
        let detail = format!(
            "{} skill(s), {} new, {} active, {} dropped",
            states.len(),
            added.len(),
            states.iter().filter(|state| state.active).count(),
            dropped.len()
        );
        self.emit(SkillEvent::new("skills", SkillEventKind::Reloaded).with_detail(detail.clone()))
            .await;
        tracing::info!(
            skills = states.len(),
            added = added.len(),
            dropped = dropped.len(),
            diagnostics = discovery.diagnostics.len(),
            "{detail}"
        );
        states
    }

    /// Replaces the contributing extensions and re-discovers.
    ///
    /// Used after an extension reload: the packages on disk are unchanged, but
    /// the set of extensions that contribute some is not.
    pub async fn rebuild(
        self: &Arc<Self>,
        providers: Vec<Arc<dyn SkillProvider>>,
    ) -> Vec<SkillState> {
        {
            let mut current = self
                .providers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *current = providers;
        }
        self.discover().await
    }

    fn providers(&self) -> Vec<Arc<dyn SkillProvider>> {
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Every discovered skill, sorted by name.
    #[must_use]
    pub fn list(&self) -> Vec<SkillState> {
        let index = self.lock();
        index
            .skills
            .values()
            .map(|entry| {
                entry
                    .descriptor
                    .state(index.activations.get(entry.descriptor.name()))
            })
            .collect()
    }

    /// State of one skill.
    #[must_use]
    pub fn state_of(&self, name: &SkillName) -> Option<SkillState> {
        let index = self.lock();
        index
            .skills
            .get(name)
            .map(|entry| entry.descriptor.state(index.activations.get(name)))
    }

    /// Currently active skills, in activation order.
    #[must_use]
    pub fn active(&self) -> Vec<SkillState> {
        let index = self.lock();
        let mut active: Vec<(u64, SkillState)> = index
            .activations
            .iter()
            .filter_map(|(name, state)| {
                index
                    .skills
                    .get(name)
                    .map(|entry| (state.sequence, entry.descriptor.state(Some(state))))
            })
            .collect();
        active.sort_by_key(|(sequence, _)| *sequence);
        active.into_iter().map(|(_, state)| state).collect()
    }

    /// Characters of instructions all active skills contribute together.
    #[must_use]
    pub fn active_chars(&self) -> usize {
        self.lock()
            .activations
            .values()
            .map(|state| state.chars)
            .sum()
    }

    /// Discovery diagnostics, for `--list-skills` and `/skills`.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> {
        self.lock().diagnostics.clone()
    }

    /// The prompt section that tells the model which skills it may activate.
    ///
    /// Only model-invocable skills are named; a skill the user reserved for
    /// themselves must not leak into the model's menu.
    #[must_use]
    pub fn index_section(&self) -> Option<String> {
        let index = self.lock();
        let mut section = String::from(
            "Skills are self-contained packages: instructions, references, assets and scripts. \
             The list below is the whole menu; you have not read any of them yet. To use one, \
             call the `skill` tool with action `load` and its name (plus arguments when the user \
             gave them), then follow the instructions it returns. Read a bundled file with action \
             `read`, and list the menu with action `list`. Do not guess what a skill says.\n",
        );
        let mut count = 0;
        for entry in index.skills.values() {
            if !entry.descriptor.model_invocable() {
                continue;
            }
            let descriptor = &entry.descriptor;
            count += 1;
            section.push_str("- `");
            section.push_str(descriptor.name().as_str());
            section.push_str("` (");
            section.push_str(&descriptor.source.label());
            section.push_str("): ");
            section.push_str(&first_line(descriptor.description(), 240));
            if !descriptor.metadata.allowed_tools.is_empty() {
                section.push_str(" — declares tools: ");
                section.push_str(&descriptor.metadata.allowed_tools.join(", "));
            }
            section.push('\n');
        }
        if count == 0 {
            return None;
        }
        let active = self.active();
        if !active.is_empty() {
            section.push_str("Active: ");
            section.push_str(
                &active
                    .iter()
                    .map(|state| {
                        let arguments = state
                            .arguments
                            .as_deref()
                            .filter(|arguments| !arguments.trim().is_empty())
                            .map_or_else(String::new, |arguments| format!(" ({arguments})"));
                        format!("`{}`{arguments}", state.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            section.push('\n');
        }
        Some(section.trim_end().to_string())
    }

    /// Activates one skill and returns its rendered instructions.
    pub async fn activate(
        &self,
        name: &str,
        arguments: &str,
        caller: SkillCaller,
    ) -> Result<SkillActivation, SkillError> {
        let name = SkillName::new(name)?;
        let (descriptor, inline) = {
            let index = self.lock();
            let entry = index.skills.get(&name).ok_or_else(|| SkillError::Unknown {
                name: name.to_string(),
            })?;
            (entry.descriptor.clone(), entry.inline.clone())
        };
        match caller {
            SkillCaller::User if !descriptor.metadata.user_invocable => {
                return Err(SkillError::NotUserInvocable {
                    name: name.to_string(),
                });
            }
            SkillCaller::Model if !descriptor.model_invocable() => {
                return Err(SkillError::NotModelInvocable {
                    name: name.to_string(),
                });
            }
            _ => {}
        }

        let body = match &inline {
            Some(inline) => truncate(
                inline.instructions.trim().to_string(),
                self.config.max_instructions_chars,
            ),
            None => self.read_instructions(&descriptor)?,
        };
        let arguments = SkillArguments::parse(arguments);
        let rendered = arguments.render(&body);
        let instructions = truncate(rendered, self.config.max_instructions_chars);
        let chars = instructions.chars().count();

        let already_active;
        {
            let mut index = self.lock_write();
            let existing = index.activations.get(&name).cloned();
            already_active = existing
                .as_ref()
                .is_some_and(|state| state.arguments == arguments.raw.trim());
            let other: usize = index
                .activations
                .iter()
                .filter(|(key, _)| **key != name)
                .map(|(_, state)| state.chars)
                .sum();
            if other.saturating_add(chars) > self.config.max_active_chars {
                return Err(SkillError::Limit {
                    name: name.to_string(),
                    limit: "the active skill budget".to_string(),
                    detail: format!(
                        "{other} characters are already active and this skill needs {chars}; \
                         deactivate a skill first (or raise the budget)"
                    ),
                });
            }
            index.sequence += 1;
            let sequence = index.sequence;
            index.activations.insert(
                name.clone(),
                SkillActivationState {
                    arguments: arguments.raw.trim().to_string(),
                    chars,
                    sequence,
                },
            );
        }

        let state = self.state_of(&name).ok_or_else(|| SkillError::Unknown {
            name: name.to_string(),
        })?;
        self.emit(
            SkillEvent::new(name.as_str(), SkillEventKind::Activated)
                .with_source(state.source.label())
                .with_detail(if already_active {
                    format!("{chars} characters (re-activated)")
                } else {
                    format!("{chars} characters")
                }),
        )
        .await;
        tracing::info!(skill = %name, caller = ?caller, chars, already_active, "skill activated");
        Ok(SkillActivation {
            skill: state,
            instructions,
            already_active,
            chars,
        })
    }

    /// Removes a skill from the active set.
    pub async fn deactivate(&self, name: &str) -> Result<SkillState, SkillError> {
        let name = SkillName::new(name)?;
        let removed = self.lock_write().activations.remove(&name);
        let state = self.state_of(&name).ok_or_else(|| SkillError::Unknown {
            name: name.to_string(),
        })?;
        if removed.is_some() {
            self.emit(SkillEvent::new(name.as_str(), SkillEventKind::Deactivated))
                .await;
        }
        Ok(state)
    }

    /// Removes every activation, for a session boundary.
    ///
    /// Activation is session-scoped memory: the instructions were injected into
    /// the conversation that is going away, and the `allowed-tools` narrowing it
    /// may have installed must not restrict the next session's tools.
    ///
    /// Returns how many were active.
    pub async fn deactivate_all(&self) -> usize {
        let names = {
            let mut index = self.lock_write();
            let names = index.activations.keys().cloned().collect::<Vec<_>>();
            index.activations.clear();
            names
        };
        for name in &names {
            self.emit(SkillEvent::new(name.as_str(), SkillEventKind::Deactivated))
                .await;
        }
        if !names.is_empty() {
            tracing::info!(
                count = names.len(),
                "skills deactivated at a session boundary"
            );
        }
        names.len()
    }

    /// Reads one resource file of a skill, refusing anything outside its root.
    pub fn read_resource(&self, name: &str, path: &str) -> Result<SkillResource, SkillError> {
        let name = SkillName::new(name)?;
        let (descriptor, inline) = {
            let index = self.lock();
            let entry = index.skills.get(&name).ok_or_else(|| SkillError::Unknown {
                name: name.to_string(),
            })?;
            (entry.descriptor.clone(), entry.inline.clone())
        };
        if let Some(inline) = inline {
            let Some(content) = inline.resources.get(path) else {
                return Err(SkillError::ResourceNotFound {
                    name: name.to_string(),
                    path: path.to_string(),
                });
            };
            let bytes = u64::try_from(content.len()).unwrap_or(u64::MAX);
            return Ok(SkillResource {
                path: path.to_string(),
                content: content.clone(),
                bytes,
                truncated: false,
            });
        }
        let root = descriptor
            .root
            .clone()
            .ok_or_else(|| SkillError::ResourceDenied {
                path: path.to_string(),
                reason: "the skill has no directory".to_string(),
            })?;
        let resolved = resolve_path(&root, path)?;
        let metadata =
            std::fs::metadata(&resolved).map_err(|error| SkillError::ResourceNotFound {
                name: name.to_string(),
                path: format!("{path} ({error})"),
            })?;
        if metadata.is_dir() {
            return Err(SkillError::ResourceDenied {
                path: path.to_string(),
                reason: "is a directory; list it with the shell tool".to_string(),
            });
        }
        let bytes = metadata.len();
        let raw = std::fs::read(&resolved).map_err(|error| SkillError::ResourceDenied {
            path: path.to_string(),
            reason: format!("could not be read: {error}"),
        })?;
        if looks_binary(&raw) {
            // A NUL byte is valid UTF-8, so this check cannot live in the
            // decoding branch: an image would otherwise arrive as text.
            return Err(SkillError::ResourceDenied {
                path: path.to_string(),
                reason: "is binary; open it with the shell tool".to_string(),
            });
        }
        let cap = usize::try_from(self.config.max_resource_bytes).unwrap_or(usize::MAX);
        let slice = &raw[..raw.len().min(cap)];
        let (content, truncated) = if let Ok(text) = std::str::from_utf8(slice) {
            (text.to_string(), raw.len() > cap)
        } else {
            // A multi-byte character straddled the limit: cut at a boundary.
            let mut end = slice.len();
            while end > 0 && std::str::from_utf8(&slice[..end]).is_err() {
                end -= 1;
            }
            (
                String::from_utf8_lossy(&slice[..end]).to_string(),
                raw.len() > end,
            )
        };
        Ok(SkillResource {
            path: path.to_string(),
            content: truncate(content, cap),
            bytes,
            truncated,
        })
    }

    /// Declared tools of the most recently activated skill that declares any.
    ///
    /// The guard reads this to enforce `allowed-tools`; the harness permission
    /// system stays authoritative, this only narrows what the model may reach
    /// while a skill drives the turn.
    #[must_use]
    pub fn allowed_tools_constraint(&self) -> Option<(SkillName, Vec<String>)> {
        let index = self.lock();
        let (name, _) = index
            .activations
            .iter()
            .max_by_key(|(_, state)| state.sequence)?;
        let entry = index.skills.get(name)?;
        let tools = &entry.descriptor.metadata.allowed_tools;
        if tools.is_empty() {
            None
        } else {
            Some((name.clone(), tools.clone()))
        }
    }

    /// True when nothing was discovered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().skills.is_empty()
    }

    /// Number of discovered skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().skills.len()
    }

    /// The budget configuration.
    #[must_use]
    pub fn config(&self) -> &SkillConfig {
        &self.config
    }

    fn read_instructions(&self, descriptor: &SkillDescriptor) -> Result<String, SkillError> {
        let entry = descriptor
            .entry
            .clone()
            .ok_or_else(|| SkillError::InvalidPackage {
                name: descriptor.name().to_string(),
                reason: "no SKILL.md".to_string(),
            })?;
        let metadata = std::fs::metadata(&entry).map_err(|error| SkillError::InvalidPackage {
            name: descriptor.name().to_string(),
            reason: format!("{SKILL_FILE} disappeared: {error}"),
        })?;
        if metadata.len() > MAX_INSTRUCTIONS_BYTES {
            return Err(SkillError::Limit {
                name: descriptor.name().to_string(),
                limit: "the instructions size limit".to_string(),
                detail: format!(
                    "{SKILL_FILE} is {} bytes, over {MAX_INSTRUCTIONS_BYTES}",
                    metadata.len()
                ),
            });
        }
        let text = std::fs::read_to_string(&entry).map_err(|error| SkillError::InvalidPackage {
            name: descriptor.name().to_string(),
            reason: format!("{SKILL_FILE} could not be read: {error}"),
        })?;
        let body = frontmatter::parse(&text)
            .map(|parsed| parsed.body)
            .unwrap_or(text);
        Ok(truncate(
            body.trim().to_string(),
            self.config.max_instructions_chars,
        ))
    }

    async fn emit(&self, event: SkillEvent) {
        self.bus.emit(crate::api::HarnessEvent::Skill(event)).await;
    }

    fn lock(&self) -> std::sync::RwLockReadGuard<'_, Index> {
        self.index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Index> {
        self.index
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Resolves a resource path inside a skill root.
///
/// Rejects absolute paths, `..` components and symlinks that leave the package,
/// then verifies the canonical target still starts with the canonical root.
pub fn resolve_path(root: &Path, path: &str) -> Result<PathBuf, SkillError> {
    let denied = |reason: &str| SkillError::ResourceDenied {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(denied("the path is empty"));
    }
    if trimmed.starts_with('~') {
        return Err(denied("paths are relative to the skill root"));
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() {
        return Err(denied("absolute paths are not allowed"));
    }
    if candidate
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(denied("`..` is not allowed"));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|error| SkillError::ResourceDenied {
            path: path.to_string(),
            reason: format!("the skill root is unreadable: {error}"),
        })?;
    let joined = canonical_root.join(candidate);
    let canonical = joined
        .canonicalize()
        .map_err(|error| SkillError::ResourceNotFound {
            name: root
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().to_string()),
            path: format!("{trimmed} ({error})"),
        })?;
    if !canonical.starts_with(&canonical_root) {
        return Err(denied("the path leaves the skill root"));
    }
    Ok(canonical)
}

fn truncate(mut text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    text = kept;
    text.push_str("...");
    text
}

fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|byte| *byte == 0)
}

fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > max {
        line.chars().take(max.saturating_sub(3)).collect::<String>() + "..."
    } else {
        line.to_string()
    }
}

/// Resources of a descriptor, for interfaces that show what a package holds.
#[must_use]
pub fn resource_summary(resources: &SkillResources) -> String {
    resources.summary()
}

/// Source label helper used by the app and the tests.
#[must_use]
pub fn source_label(source: &SkillSource) -> String {
    source.label()
}

//! The skills marketplace contract.
//!
//! The harness integrates exactly one marketplace — skills.sh and its official
//! CLI — but the runtime never talks to it. A frontend reaches the marketplace
//! through [`crate::api::FrontendApi::marketplace`], and the implementation lives in
//! the composition layer, which owns process and network access.
//!
//! Skills are installed into a directory the harness already discovers, so an
//! installation becomes visible through a skill rescan and needs no restart.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Where an installation goes.
///
/// The marketplace CLI installs into the agent directories it knows, and the
/// harness discovers those directories, so a scope is a project root or the
/// user's home rather than an arbitrary path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallScope {
    /// Install into the project at this root (the CLI's project scope).
    Project(PathBuf),
    /// Install for the current user (the CLI's global scope).
    Global,
}

impl InstallScope {
    /// Project root of a project scope.
    #[must_use]
    pub fn project_root(&self) -> Option<&PathBuf> {
        match self {
            Self::Project(root) => Some(root),
            Self::Global => None,
        }
    }

    /// Label for interfaces and errors.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Project(root) => format!("project ({})", root.display()),
            Self::Global => "global".to_string(),
        }
    }
}

/// One skill as the marketplace describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketplaceSkill {
    /// Skill name (the installable identifier when `source` is empty).
    pub name: String,
    /// Repository or package identifier the marketplace resolves, for example
    /// `owner/repo` or `owner/repo/skill`.
    pub source: String,
    /// Directory of the skill inside its repository, when the marketplace
    /// reports one.
    pub directory: Option<String>,
    /// Description from the skill's metadata.
    pub description: String,
    /// Publisher or organisation.
    pub publisher: Option<String>,
    /// Repository URL.
    pub repository: Option<String>,
    /// Canonical page on the marketplace site.
    pub homepage: Option<String>,
    /// Install count, when the marketplace reports one.
    pub installs: Option<u64>,
    /// Whether a skill of this name is already installed.
    #[serde(default)]
    pub installed: bool,
}

impl MarketplaceSkill {
    /// Creates a result with the required fields.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        source: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            source: source.into(),
            directory: None,
            description: description.into(),
            publisher: None,
            repository: None,
            homepage: None,
            installs: None,
            installed: false,
        }
    }
}

/// What an install or update changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReport {
    /// Skill that was installed.
    pub skill: String,
    /// Directory that received the package.
    pub path: PathBuf,
    /// Resolved repository or package identifier.
    pub source: Option<String>,
    /// Files written, when the marketplace reports them.
    pub files: Option<usize>,
    /// True when an existing installation was replaced.
    pub updated: bool,
    /// Output of the official CLI, for inspection and logs.
    pub output: String,
}

/// What a removal deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveReport {
    /// Skill that was removed.
    pub skill: String,
    /// Directories that were deleted.
    pub paths: Vec<PathBuf>,
    /// Output of the official CLI.
    pub output: String,
}

/// A remote package resolved to a concrete source and directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSkill {
    /// Marketplace result.
    pub skill: MarketplaceSkill,
    /// Repository identifier the CLI installs from (`owner/repo`).
    pub repository: String,
    /// Path of the skill inside the repository.
    pub directory: Option<String>,
    /// Files the package is expected to contain.
    pub expected_files: Vec<String>,
}

/// The only marketplace the harness integrates.
#[async_trait]
pub trait SkillMarketplace: Send + Sync {
    /// Identifier of the marketplace implementation (`"skills.sh"`).
    fn id(&self) -> String;

    /// Human-readable display name.
    fn display_name(&self) -> String {
        self.id()
    }

    /// Searches the marketplace.
    async fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MarketplaceSkill>, MarketplaceError>;

    /// Resolves one skill by name or identifier.
    async fn info(&self, name: &str) -> Result<MarketplaceSkill, MarketplaceError>;

    /// Installs a skill into the scope's agent directory.
    async fn install(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<InstallReport, MarketplaceError>;

    /// Updates an installed skill in place.
    async fn update(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<InstallReport, MarketplaceError>;

    /// Removes an installed skill.
    async fn remove(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<RemoveReport, MarketplaceError>;
}

impl fmt::Debug for dyn SkillMarketplace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillMarketplace")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

/// Convenience alias for a shared marketplace.
pub type SharedMarketplace = Arc<dyn SkillMarketplace>;

/// Why a marketplace operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MarketplaceError {
    /// The marketplace could not be reached.
    #[error("marketplace unavailable: {0}")]
    Unavailable(String),
    /// No skill matches.
    #[error("no skill matches `{0}`")]
    NotFound(String),
    /// Several skills match and the name is not specific enough.
    #[error("`{query}` matches several skills: {candidates}")]
    Ambiguous {
        /// Query that was ambiguous.
        query: String,
        /// Matching identifiers.
        candidates: String,
    },
    /// The marketplace returned something unusable.
    #[error("invalid marketplace data: {0}")]
    Invalid(String),
    /// The package failed validation after download.
    #[error("the package was rejected: {0}")]
    Rejected(String),
    /// The command line tool the marketplace needs is missing.
    #[error("the required command is missing: {0}")]
    MissingTool(String),
    /// The tool exited with an error.
    #[error("{command} failed ({status}): {message}")]
    Command {
        /// Command that failed.
        command: String,
        /// Exit status description.
        status: String,
        /// Captured output.
        message: String,
    },
    /// Filesystem failure while installing.
    #[error("install failed: {0}")]
    Io(String),
    /// The skill is already installed.
    #[error("skill `{0}` is already installed")]
    AlreadyInstalled(String),
    /// The skill is not installed, so there is nothing to update or remove.
    #[error("skill `{0}` is not installed here")]
    NotInstalled(String),
}

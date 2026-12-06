//! The skills.sh marketplace, driven through the official Vercel Labs CLI.
//!
//! skills.sh is the only marketplace this harness integrates. The CLI
//! (`npx skills`) owns discovery, download, package layout and the lock file, so
//! this module only runs it, parses what it prints, and verifies the result
//! landed in a directory the harness already discovers.
//!
//! Nothing here runs a bundled script: an installation is files on disk, and the
//! runtime decides when the model may read them.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use harness_api::{
    InstallReport, InstallScope, MarketplaceError, MarketplaceSkill, RemoveReport, SkillMarketplace,
};
use tokio::process::Command;

/// How long one CLI invocation may take.
const CLI_TIMEOUT: Duration = Duration::from_secs(180);

/// The marketplace id, for reports and errors.
pub const MARKETPLACE_ID: &str = "skills.sh";

/// The marketplace the harness integrates, through `npx skills`.
#[derive(Debug, Clone)]
pub struct SkillsSh {
    /// Where project-scope installs land (the CLI's working directory).
    project_root: PathBuf,
    /// Executable that runs the CLI.
    program: String,
    /// Arguments before the CLI subcommand.
    prefix: Vec<String>,
}

impl SkillsSh {
    /// Creates the marketplace over a project root.
    #[must_use]
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        Self {
            project_root: project_root.into(),
            program: std::env::var("HARNESS_SKILLS_CLI").unwrap_or_else(|_| "npx".to_string()),
            prefix: vec!["--yes".to_string(), "skills".to_string()],
        }
    }

    /// The current user's home directory, when it can be determined.
    #[must_use]
    pub fn home() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }

    /// Directory the CLI installs a project skill into.
    #[must_use]
    pub fn project_dir(root: &Path, name: &str) -> PathBuf {
        root.join(".agents").join("skills").join(name)
    }

    /// Directory the CLI installs a global skill into.
    #[must_use]
    pub fn global_dir(name: &str) -> Option<PathBuf> {
        Self::home().map(|home| home.join(".agents").join("skills").join(name))
    }

    async fn resolve(&self, name: &str) -> Result<MarketplaceSkill, MarketplaceError> {
        let wanted = name.trim();
        if wanted.is_empty() {
            return Err(MarketplaceError::Invalid("a skill name is required".into()));
        }
        let candidates = self.search(wanted, 20).await?;
        let exact: Vec<&MarketplaceSkill> = candidates
            .iter()
            .filter(|skill| skill.name.eq_ignore_ascii_case(wanted))
            .collect();
        let pool: Vec<&MarketplaceSkill> = if exact.is_empty() {
            candidates.iter().collect()
        } else {
            exact
        };
        let mut best: Vec<&MarketplaceSkill> = pool;
        best.sort_by_key(|skill| std::cmp::Reverse(skill.installs.unwrap_or(0)));
        match best.first() {
            Some(skill) if best.len() == 1 || skill.installs.is_some() => Ok((*skill).clone()),
            Some(_) => {
                let candidates = best
                    .iter()
                    .map(|skill| format!("{}@{}", skill.source, skill.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(MarketplaceError::Ambiguous {
                    query: wanted.to_string(),
                    candidates,
                })
            }
            None => Err(MarketplaceError::NotFound(wanted.to_string())),
        }
    }

    /// Runs the CLI and returns stdout, mapping a non-zero exit to an error.
    async fn run(&self, args: &[String], cwd: &Path) -> Result<String, MarketplaceError> {
        let command = format!(
            "{} {} {}",
            self.program,
            self.prefix.join(" "),
            args.join(" ")
        );
        let mut process = Command::new(&self.program);
        process
            .args(&self.prefix)
            .args(args)
            .current_dir(cwd)
            // The CLI falls back to an interactive picker without a query; the
            // harness always passes one, and a closed stdin keeps it from
            // waiting for a terminal that is busy running the interface.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(CLI_TIMEOUT, process.output())
            .await
            .map_err(|_| {
                MarketplaceError::Unavailable(format!(
                    "`{command}` did not finish within {}s",
                    CLI_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => MarketplaceError::MissingTool(format!(
                    "{} (install Node.js 22.20+ to use skills.sh)",
                    self.program
                )),
                _ => MarketplaceError::Unavailable(format!("`{command}` could not start: {error}")),
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            let message = first_meaningful(&stderr, &stdout);
            return Err(MarketplaceError::Command {
                command,
                status: output
                    .status
                    .code()
                    .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                message,
            });
        }
        Ok(stdout)
    }

    fn scope_dir(&self, scope: &InstallScope, name: &str) -> Option<PathBuf> {
        match scope {
            InstallScope::Project(_) => Some(Self::project_dir(&self.project_root, name)),
            InstallScope::Global => Self::global_dir(name),
        }
    }

    fn scope_cwd(&self, scope: &InstallScope) -> PathBuf {
        scope
            .project_root()
            .cloned()
            .unwrap_or_else(|| self.project_root.clone())
    }

    fn scope_flags(scope: &InstallScope) -> Vec<String> {
        match scope {
            InstallScope::Project(_) => Vec::new(),
            InstallScope::Global => vec!["-g".to_string()],
        }
    }
}

/// True when `name` is a single, ordinary path segment.
///
/// A skill name reaches `join` and, on removal, `remove_dir_all`. An empty name,
/// an absolute path, a separator or a `..` component would let it name something
/// outside the skills root.
fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains('\0')
        && !trimmed.starts_with('-')
}

fn validate_name(name: &str) -> Result<(), MarketplaceError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(MarketplaceError::Invalid(format!(
            "`{name}` is not a skill name: one directory name is required, without a separator"
        )))
    }
}

/// Parses `npx skills find <query>` output.
///
/// Each result is two lines: the identifier and install count, then the
/// canonical skills.sh page. Lines the CLI adds for humans are ignored, and an
/// unexpected shape produces no result rather than a wrong one.
#[must_use]
pub fn parse_search(output: &str) -> Vec<MarketplaceSkill> {
    let mut results: Vec<MarketplaceSkill> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if let Some(slug) = line.strip_prefix("└ ") {
            if let Some(last) = results.last_mut()
                && last.homepage.is_none()
            {
                last.homepage = Some(slug.trim().to_string());
            }
            continue;
        }
        let Some((installs_text, _)) = line.rsplit_once(" installs") else {
            continue;
        };
        let Some((identifier, installs_text)) = installs_text.rsplit_once(' ') else {
            continue;
        };
        let identifier = identifier.trim();
        let Some((source, name)) = identifier.rsplit_once('@') else {
            continue;
        };
        if !source.contains('/') || name.is_empty() {
            continue;
        }
        let installs = parse_installs(installs_text.trim());
        let mut skill = MarketplaceSkill::new(name, source, String::new());
        skill.installs = installs;
        results.push(skill);
    }
    results
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
/// Parses `npx skills add <source> -l` into `(name, description)` pairs.
///
/// The listing is human output: a boxed name line followed by a deeper boxed
/// description line. Category headings are shallower and are skipped, so an
/// unexpected shape costs a description rather than producing a wrong skill.
#[must_use]
pub fn parse_listing(output: &str) -> Vec<(String, String)> {
    let mut skills: Vec<(String, String)> = Vec::new();
    let mut expect_description = false;
    for line in output.lines() {
        let Some(body) = line.trim_start().strip_prefix('│') else {
            continue;
        };
        let indent = body.len() - body.trim_start().len();
        let text = body.trim();
        if text.is_empty() {
            continue;
        }
        if indent == 4 {
            skills.push((text.to_string(), String::new()));
            expect_description = true;
        } else if indent >= 6 && expect_description {
            if text.starts_with("Use --skill") || text.starts_with("Install with") {
                continue;
            }
            if let Some(last) = skills.last_mut() {
                last.1 = text.to_string();
            }
            expect_description = false;
        }
    }
    skills
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn parse_installs(text: &str) -> Option<u64> {
    let (number, multiplier) = match text.chars().last() {
        Some('K') => (&text[..text.len() - 1], 1_000.0),
        Some('M') => (&text[..text.len() - 1], 1_000_000.0),
        _ => (text, 1.0),
    };
    let value: f64 = number.replace(',', "").parse().ok()?;
    Some((value * multiplier).round() as u64)
}

fn first_meaningful(stderr: &str, stdout: &str) -> String {
    let source = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let text = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("npm notice"))
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        "no output".to_string()
    } else if text.len() > 2000 {
        format!("{}…", &text[..2000])
    } else {
        text
    }
}

fn count_files(directory: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // `skills add -a codex` may leave symlinks; count their targets as files.
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            count += count_files(&path);
        } else {
            count += 1;
        }
    }
    count
}

#[async_trait]
impl SkillMarketplace for SkillsSh {
    fn id(&self) -> String {
        MARKETPLACE_ID.to_string()
    }

    fn display_name(&self) -> String {
        "skills.sh".to_string()
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MarketplaceSkill>, MarketplaceError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(MarketplaceError::Invalid(
                "a search needs a query".to_string(),
            ));
        }
        let output = self
            .run(&["find".to_string(), query.to_string()], &self.project_root)
            .await?;
        let mut results = parse_search(&output);
        results.truncate(limit.max(1));
        if results.is_empty() {
            return Err(MarketplaceError::NotFound(query.to_string()));
        }
        Ok(results)
    }

    async fn info(&self, name: &str) -> Result<MarketplaceSkill, MarketplaceError> {
        let mut resolved = self.resolve(name).await?;
        // The listing carries the description and proves the skill exists in the
        // repository the marketplace pointed at.
        if let Ok(output) = self
            .run(
                &["add".to_string(), resolved.source.clone(), "-l".to_string()],
                &self.project_root,
            )
            .await
            && let Some((_, description)) = parse_listing(&output)
                .into_iter()
                .find(|(skill, _)| skill == &resolved.name)
        {
            resolved.description = description;
        }
        Ok(resolved)
    }

    async fn install(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<InstallReport, MarketplaceError> {
        let resolved = self.resolve(name).await?;
        let existing = self.scope_dir(scope, &resolved.name);
        let updated = existing.as_ref().is_some_and(|path| path.exists());
        let mut args = vec!["add".to_string(), resolved.source.clone()];
        args.extend([
            "--skill".to_string(),
            resolved.name.clone(),
            "-a".to_string(),
            "codex".to_string(),
            "-y".to_string(),
        ]);
        args.extend(Self::scope_flags(scope));
        let cwd = self.scope_cwd(scope);
        std::fs::create_dir_all(&cwd)
            .map_err(|error| MarketplaceError::Io(format!("{}: {error}", cwd.display())))?;
        let output = self.run(&args, &cwd).await?;

        let path = existing.ok_or_else(|| {
            MarketplaceError::Unavailable("no home directory for a global install".to_string())
        })?;
        if !path.exists() {
            return Err(MarketplaceError::Rejected(format!(
                "`{}` was not installed into {}: {}",
                resolved.name,
                path.display(),
                first_meaningful("", &output)
            )));
        }
        let identifier = format!("{}@{}", resolved.source, resolved.name);
        Ok(InstallReport {
            skill: resolved.name,
            path: path.clone(),
            source: Some(identifier),
            files: Some(count_files(&path)),
            updated,
            output: first_meaningful("", &output),
        })
    }

    async fn update(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<InstallReport, MarketplaceError> {
        let mut args = vec!["update".to_string(), name.to_string(), "-y".to_string()];
        args.extend(Self::scope_flags(scope));
        let cwd = self.scope_cwd(scope);
        let output = self.run(&args, &cwd).await?;
        let path = self
            .scope_dir(scope, name)
            .filter(|path| path.exists())
            .ok_or_else(|| MarketplaceError::NotInstalled(name.to_string()))?;
        Ok(InstallReport {
            skill: name.to_string(),
            path: path.clone(),
            source: None,
            files: Some(count_files(&path)),
            updated: true,
            output: first_meaningful("", &output),
        })
    }

    async fn remove(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<RemoveReport, MarketplaceError> {
        // A name is one directory below a skills root. Without this check,
        // `/skills remove ../../Documents` would resolve outside it and the
        // directory would be deleted recursively.
        validate_name(name)?;
        // What exists now is what "removed" means; the CLI may delete the
        // directory itself, so the check has to happen before it runs.
        let candidates: Vec<PathBuf> = [
            self.scope_dir(scope, name),
            Self::home().map(|home| home.join(".claude").join("skills").join(name)),
            scope
                .project_root()
                .map(|root| root.join(".claude").join("skills").join(name)),
        ]
        .into_iter()
        .flatten()
        .filter(|path| path.exists())
        .collect();
        if candidates.is_empty() {
            return Err(MarketplaceError::NotInstalled(name.to_string()));
        }
        let mut args = vec!["remove".to_string(), name.to_string(), "-y".to_string()];
        args.extend(Self::scope_flags(scope));
        let cwd = self.scope_cwd(scope);
        let output = self.run(&args, &cwd).await?;
        for candidate in &candidates {
            // A skill installed by hand is not in the CLI's lock file, so the CLI
            // skips it; removing the directory is then the whole operation.
            if candidate.exists() {
                std::fs::remove_dir_all(candidate).map_err(|error| {
                    MarketplaceError::Io(format!("{}: {error}", candidate.display()))
                })?;
            }
        }
        Ok(RemoveReport {
            skill: name.to_string(),
            paths: candidates,
            output: first_meaningful("", &output),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIND_OUTPUT: &str = "\
npm notice run npx
npm notice run 'add-skill' find typescript

Install with npx skills add <owner/repo@skill>

wshobson/agents@typescript-advanced-types 103.2K installs
└ https://skills.sh/wshobson/agents/typescript-advanced-types

github/awesome-copilot@javascript-typescript-jest 14.8K installs
└ https://skills.sh/github/awesome-copilot/javascript-typescript-jest

jeffallan/claude-skills@typescript-pro 998 installs
└ https://skills.sh/jeffallan/claude-skills/typescript-pro
";

    #[test]
    fn a_name_is_one_directory_segment() {
        for name in ["playwright-cli", "my_skill", "skill.v2"] {
            assert!(valid_name(name), "`{name}` is a skill name");
        }
        for name in [
            "",
            "   ",
            ".",
            "..",
            "../secrets",
            "a/b",
            "/etc",
            "a\\b",
            "-rf",
        ] {
            assert!(!valid_name(name), "`{name}` must be refused");
        }
    }

    #[test]
    fn search_output_is_parsed_into_results() {
        let results = parse_search(FIND_OUTPUT);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].name, "typescript-advanced-types");
        assert_eq!(results[0].source, "wshobson/agents");
        assert_eq!(results[0].installs, Some(103_200));
        assert_eq!(
            results[0].homepage.as_deref(),
            Some("https://skills.sh/wshobson/agents/typescript-advanced-types")
        );
        assert_eq!(results[2].installs, Some(998));
    }

    #[test]
    fn human_lines_produce_no_results() {
        assert!(parse_search("Install with npx skills add <owner/repo@skill>").is_empty());
        assert!(parse_search("").is_empty());
        assert!(parse_search("no skills found").is_empty());
    }

    #[test]
    fn a_repository_listing_yields_names_and_descriptions() {
        let listing = "\
│  General
│
│    frontend-design
│
│      Guidance for distinctive visual design.
│
│    webapp-testing
│
│      Test local web applications with Playwright.
│
└  Use --skill <name> to install specific skills
";
        let parsed = parse_listing(listing);
        assert_eq!(
            parsed,
            vec![
                (
                    "frontend-design".to_string(),
                    "Guidance for distinctive visual design.".to_string()
                ),
                (
                    "webapp-testing".to_string(),
                    "Test local web applications with Playwright.".to_string()
                ),
            ]
        );
        assert!(parse_listing("no listing here").is_empty());
    }

    #[test]
    fn install_directories_follow_the_cli_layout() {
        assert_eq!(
            SkillsSh::project_dir(Path::new("/p"), "pdf"),
            PathBuf::from("/p/.agents/skills/pdf")
        );
    }

    #[tokio::test]
    async fn a_missing_cli_is_reported_as_a_missing_tool() {
        let marketplace = SkillsSh {
            project_root: std::env::temp_dir(),
            program: "definitely-not-a-real-cli-binary".to_string(),
            prefix: Vec::new(),
        };
        let error = marketplace
            .search("pdf", 5)
            .await
            .expect_err("missing tool");
        assert!(
            matches!(error, MarketplaceError::MissingTool(_)),
            "{error:?}"
        );
    }
}
